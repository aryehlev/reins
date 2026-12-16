// A subscription to the events of one run (section 8.5), read as an async iterator.

import { ClosedError, describeThrown, isCode } from "./errors.ts";
import type { ReinsEvent } from "./events.ts";

/**
 * How many undelivered events a subscription holds before it drops ephemeral events
 * (model.delta, tool.progress) that arrive; it also drops them beyond MAX_QUEUED_BYTES of
 * undelivered ephemeral events. Dropped events are counted in Subscription.dropped.
 */
export const MAX_QUEUED_EPHEMERAL = 1024;

/**
 * How many undelivered durable events a subscription holds by default (ClientOptions.maxQueuedEvents).
 * Durable events are never lost: at this bound, or at MAX_QUEUED_BYTES, the subscription
 * unsubscribes and drops what arrives, and once the consumer has read every queued event it
 * subscribes again after the last durable event it holds, so the runtime sends the rest again from
 * its log (section 8.5). A slow consumer thus holds bounded memory.
 */
export const MAX_QUEUED_EVENTS = 4096;

/**
 * How many bytes of undelivered durable events (as they arrived on the wire, always at least one
 * event) a subscription holds by default (ClientOptions.maxQueuedBytes); undelivered ephemeral
 * events have a budget of the same size.
 */
export const MAX_QUEUED_BYTES = 32 * 1024 * 1024;

/** What a subscription needs of its client. */
export interface SubscriptionOwner {
  unsubscribe(sub: string, options?: { signal?: AbortSignal }): Promise<void>;
  forget(sub: string, subscription: Subscription): void;
  /** Subscribes the subscription again after the cursor; its start is called with the new ID. */
  resubscribe(subscription: Subscription, after: number, options?: { signal?: AbortSignal }): Promise<void>;
  /** The bounds of the durable events a subscription holds. */
  readonly queueLimits: { events: number; bytes: number };
  readonly error: Error | undefined;
}

interface Queued {
  event: ReinsEvent;
  size: number;
}

/**
 * Streams the events of one run: every durable event after the cursor, in order, then live
 * events, including ephemeral ones, until the run is in a final state. Iterate it with
 * `for await`; leaving the loop early closes it. The iteration ends after the last durable event
 * of a finished run (ended is true), after close, or with an error when the connection ended or a
 * notification did not validate (error says which).
 *
 * A consumer that falls behind loses ephemeral events only (counted in dropped). For durable ones
 * the subscription holds at most ClientOptions.maxQueuedEvents events and maxQueuedBytes bytes;
 * beyond either it unsubscribes, and once the consumer has read what it holds it subscribes again
 * after the last of them (id then changes), so the runtime sends the rest again.
 */
export class Subscription implements AsyncIterable<ReinsEvent> {
  /** The run the subscription follows. */
  readonly run: string;
  private readonly owner: SubscriptionOwner;
  private subID = "";
  private queue: Queued[] = [];
  /** Undelivered durable events, and their bytes and those of the undelivered ephemeral ones. */
  private durable = 0;
  private durableBytes = 0;
  private ephemeralBytes = 0;
  /** The seq of the last durable event queued or delivered: where a new subscription continues. */
  private resume: number;
  /** The runtime's subscription was dropped because the queue was full; next subscribes again. */
  private overflowed = false;
  /** The subscribe in flight after an overflow, which concurrent calls of next share. */
  private resubscribing: Promise<void> | undefined;
  private waiters: { resolve: (event: ReinsEvent | undefined) => void; reject: (error: unknown) => void }[] = [];
  private finished = false;
  private closedByUser = false;
  private endedByRuntime = false;
  private failure: Error | undefined;
  private droppedCount = 0;
  private position: number;
  private closing: Promise<void> | undefined;

  /** @internal */
  constructor(owner: SubscriptionOwner, run: string, after: number) {
    this.owner = owner;
    this.run = run;
    this.position = after;
    this.resume = after;
  }

  /** The subscription ID the runtime assigned. */
  get id(): string {
    return this.subID;
  }

  /**
   * The seq of the last durable event handed to the consumer (the cursor passed to subscribe
   * before any). Pass it to subscribe or events to continue without loss.
   */
  get cursor(): number {
    return this.position;
  }

  /** The number of ephemeral events dropped because the consumer fell behind. */
  get dropped(): number {
    return this.droppedCount;
  }

  /**
   * Whether the runtime ended the subscription because the run is in a final state and every
   * durable event was delivered.
   */
  get ended(): boolean {
    return this.endedByRuntime;
  }

  /**
   * Why the subscription is over: undefined after the end of the run or close; a ClosedError when
   * the connection ended; a ReinsError when a notification was invalid.
   */
  get error(): Error | undefined {
    return this.failure;
  }

  /** Whether no more events will be delivered once the queued ones are read. */
  get over(): boolean {
    return this.finished;
  }

  /** @internal Called as the reply to subscribe is read, before any notification of the subscription. */
  start(id: string): void {
    this.subID = id;
    this.overflowed = false;
  }

  /** @internal Queues an event from the reader; size is the length of its line in bytes. */
  push(event: ReinsEvent, size = 0): void {
    if (this.finished || this.closedByUser) return;
    const ephemeral = event.ephemeral === true;
    if (this.overflowed) {
      if (ephemeral) this.droppedCount++;
      return;
    }
    const waiter = this.waiters.shift();
    if (waiter !== undefined) {
      this.advance(event);
      this.deliver(event);
      waiter.resolve(event);
      return;
    }
    const limits = this.owner.queueLimits;
    if (ephemeral) {
      if (this.queue.length >= MAX_QUEUED_EPHEMERAL || (this.ephemeralBytes > 0 && this.ephemeralBytes + size > limits.bytes)) {
        this.droppedCount++;
        return;
      }
      this.ephemeralBytes += size;
    } else {
      if (this.durable > 0 && (this.durable >= limits.events || this.durableBytes + size > limits.bytes)) {
        // This event and what follows it are not queued: the runtime sends them again.
        this.overflow();
        return;
      }
      this.durable++;
      this.durableBytes += size;
      this.advance(event);
    }
    this.queue.push({ event, size });
  }

  /** Moves the point a new subscription continues from past a durable event that is kept. */
  private advance(event: ReinsEvent): void {
    if (event.ephemeral !== true && typeof event.seq === "number" && event.seq > this.resume) this.resume = event.seq;
  }

  /** Stops the runtime's subscription: what it sends from now on is dropped, and sent again later. */
  private overflow(): void {
    this.overflowed = true;
    if (this.subID === "") return;
    this.owner.forget(this.subID, this);
    this.owner.unsubscribe(this.subID, { signal: AbortSignal.timeout(5000) }).catch(() => undefined);
  }

  /** Subscribes again after the last durable event delivered, once every queued event is read. */
  private async resubscribe(signal: AbortSignal | undefined): Promise<void> {
    try {
      await this.owner.resubscribe(this, this.resume, signal === undefined ? {} : { signal });
    } catch (error) {
      // An aborted wait leaves the subscription to subscribe again at the next call.
      if (signal?.aborted === true && error === signal.reason) throw error;
      if (!this.closedByUser) this.finish(error instanceof Error ? error : new Error(describeThrown(error)), false);
      return;
    }
    if (this.closedByUser) {
      // Closed while subscribing again: the new subscription is not wanted.
      this.owner.forget(this.subID, this);
      this.owner.unsubscribe(this.subID, { signal: AbortSignal.timeout(5000) }).catch(() => undefined);
    }
  }

  /** @internal Marks the subscription over; queued events are still delivered. */
  finish(error: Error | undefined, ended: boolean): void {
    if (this.finished) return;
    this.finished = true;
    this.endedByRuntime = ended;
    this.failure = error;
    for (const waiter of this.waiters.splice(0)) {
      if (error === undefined) waiter.resolve(undefined);
      else waiter.reject(error);
    }
  }

  private deliver(event: ReinsEvent): void {
    if (event.ephemeral !== true && typeof event.seq === "number" && event.seq > this.position) {
      this.position = event.seq;
    }
  }

  /**
   * The next event, or undefined when the subscription is over without an error. It throws the
   * subscription's error once the queued events are read. Aborting the signal stops the wait (the
   * subscription stays open).
   */
  async next(options: { signal?: AbortSignal } = {}): Promise<ReinsEvent | undefined> {
    const signal = options.signal;
    for (;;) {
      if (this.closedByUser) return undefined;
      const queued = this.queue.shift();
      if (queued !== undefined) {
        const event = queued.event;
        if (event.ephemeral === true) {
          this.ephemeralBytes -= queued.size;
        } else {
          this.durable--;
          this.durableBytes -= queued.size;
        }
        this.deliver(event);
        return event;
      }
      if (this.finished) {
        if (this.failure !== undefined) throw this.failure;
        return undefined;
      }
      if (!this.overflowed) break;
      signal?.throwIfAborted();
      if (this.resubscribing === undefined) {
        const subscribing = this.resubscribe(signal);
        this.resubscribing = subscribing;
        try {
          await subscribing;
        } finally {
          if (this.resubscribing === subscribing) this.resubscribing = undefined;
        }
      } else {
        // Another call subscribes again; one subscription is enough.
        await this.resubscribing.catch(() => undefined);
      }
    }
    signal?.throwIfAborted();
    return new Promise<ReinsEvent | undefined>((resolve, reject) => {
      const waiter = {
        resolve: (value: ReinsEvent | undefined) => {
          signal?.removeEventListener("abort", onAbort);
          resolve(value);
        },
        reject: (error: unknown) => {
          signal?.removeEventListener("abort", onAbort);
          reject(error);
        },
      };
      const onAbort = () => {
        const index = this.waiters.indexOf(waiter);
        if (index >= 0) this.waiters.splice(index, 1);
        reject(signal!.reason);
      };
      signal?.addEventListener("abort", onAbort, { once: true });
      this.waiters.push(waiter);
    });
  }

  /**
   * Ends the subscription: it unsubscribes, unless the subscription is already over, and discards
   * undelivered events. It rejects with the error of unsubscribe, if any (not_found and an ended
   * connection are not errors). Every call returns the outcome of the first.
   */
  close(): Promise<void> {
    this.closing ??= this.shutdown();
    return this.closing;
  }

  private async shutdown(): Promise<void> {
    const over = this.finished || this.overflowed;
    this.closedByUser = true;
    this.queue = [];
    this.durable = this.durableBytes = this.ephemeralBytes = 0;
    for (const waiter of this.waiters.splice(0)) waiter.resolve(undefined);
    let failure: unknown;
    if (!over && this.subID !== "") {
      try {
        await this.owner.unsubscribe(this.subID, { signal: AbortSignal.timeout(5000) });
      } catch (error) {
        if (!isCode(error, "not_found") && !(error instanceof ClosedError) && this.owner.error === undefined) failure = error;
      }
      this.owner.forget(this.subID, this);
    }
    this.finish(undefined, false);
    if (failure !== undefined) throw failure;
  }

  [Symbol.asyncIterator](): AsyncIterator<ReinsEvent> {
    return {
      next: async (): Promise<IteratorResult<ReinsEvent>> => {
        const event = await this.next();
        return event === undefined ? { done: true, value: undefined } : { done: false, value: event };
      },
      return: async (): Promise<IteratorResult<ReinsEvent>> => {
        await this.close().catch(() => undefined);
        return { done: true, value: undefined };
      },
    };
  }
}
