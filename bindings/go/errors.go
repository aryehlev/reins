package reins

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"strconv"
	"time"
)

// Code is an error code: a member of the closed registry of protocol version 1 (section 4.2),
// or an application-defined code starting with "x_" (section 4.4).
type Code string

// The error registry of protocol version 1 (section 4.2). Programs branch on the code, never on
// the message.
const (
	CodeInvalidMessage        Code = "invalid_message"
	CodeUnsupportedVersion    Code = "unsupported_version"
	CodeUnsupportedOp         Code = "unsupported_op"
	CodeUnsupportedAction     Code = "unsupported_action"
	CodeUnsupportedCapability Code = "unsupported_capability"
	CodeMismatchedReply       Code = "mismatched_reply"
	CodeNotFound              Code = "not_found"
	CodeConflict              Code = "conflict"
	CodeStaleRevision         Code = "stale_revision"
	CodeRequestNotPending     Code = "request_not_pending"
	CodeAlreadyResolved       Code = "already_resolved"
	CodeRequestExpired        Code = "request_expired"
	CodeRequestInvalidated    Code = "request_invalidated"
	CodeDenied                Code = "denied"
	CodeBudgetExceeded        Code = "budget_exceeded"
	CodeDeadlineExceeded      Code = "deadline_exceeded"
	CodeCancelled             Code = "cancelled"
	CodeIsolationUnavailable  Code = "isolation_unavailable"
	CodeValidationFailed      Code = "validation_failed"
	CodeVerificationFailed    Code = "verification_failed"
	CodeToolFailed            Code = "tool_failed"
	CodeModelFailed           Code = "model_failed"
	CodeControllerFailed      Code = "controller_failed"
	CodeUnknownOutcome        Code = "unknown_outcome"
	CodeLeaseExpired          Code = "lease_expired"
	CodeUnauthorized          Code = "unauthorized"
	CodeBlocked               Code = "blocked"
	CodeInternal              Code = "internal"
)

// Codes is the closed registry of version 1, in the order of section 4.2.
var Codes = []Code{
	CodeInvalidMessage, CodeUnsupportedVersion, CodeUnsupportedOp, CodeUnsupportedAction,
	CodeUnsupportedCapability, CodeMismatchedReply, CodeNotFound, CodeConflict, CodeStaleRevision,
	CodeRequestNotPending, CodeAlreadyResolved, CodeRequestExpired, CodeRequestInvalidated,
	CodeDenied, CodeBudgetExceeded, CodeDeadlineExceeded, CodeCancelled, CodeIsolationUnavailable,
	CodeValidationFailed, CodeVerificationFailed, CodeToolFailed, CodeModelFailed,
	CodeControllerFailed, CodeUnknownOutcome, CodeLeaseExpired, CodeUnauthorized, CodeBlocked,
	CodeInternal,
}

// Registered reports whether c is in the registry of version 1.
func (c Code) Registered() bool {
	for _, code := range Codes {
		if code == c {
			return true
		}
	}
	return false
}

// Application reports whether c is an application-defined code (`x_...`).
func (c Code) Application() bool {
	return len(c) > 2 && c[:2] == "x_"
}

// Error is the structured error of the protocol (section 4.1): the error reply of an operation,
// the error of a failed run, the error a controller, tool or model returns. It works with
// errors.As:
//
//	var failure *reins.Error
//	if errors.As(err, &failure) && failure.Code == reins.CodeAlreadyResolved { ... }
//
// errors.Is(err, &reins.Error{Code: c}) matches any *Error with the code c.
type Error struct {
	// Code is what programs branch on.
	Code Code `json:"code"`
	// Message is for people. It never contains credentials.
	Message string `json:"message"`
	// Retryable is true when repeating the same request may succeed.
	Retryable bool `json:"retryable,omitempty"`
	// Data holds machine-readable details; section 4.3 defines members per code (`path`,
	// `reason`, `state`, `limit`, `missing`, `cause`, ...). Numbers are json.Number.
	Data map[string]any `json:"data,omitempty"`

	// retryableSet records an explicit "retryable": false, so that an error is written back
	// exactly as it was read.
	retryableSet bool
}

// MarshalJSON writes the members that are set; an empty Data that is not nil is written as {}.
func (e Error) MarshalJSON() ([]byte, error) {
	members := struct {
		Code      Code           `json:"code"`
		Message   string         `json:"message"`
		Retryable *bool          `json:"retryable,omitempty"`
		Data      map[string]any `json:"data,omitempty"`
	}{Code: e.Code, Message: e.Message}
	if e.Retryable || e.retryableSet {
		retryable := e.Retryable
		members.Retryable = &retryable
	}
	if e.Data != nil {
		if len(e.Data) == 0 {
			return json.Marshal(struct {
				Code      Code     `json:"code"`
				Message   string   `json:"message"`
				Retryable *bool    `json:"retryable,omitempty"`
				Data      struct{} `json:"data"`
			}{Code: members.Code, Message: members.Message, Retryable: members.Retryable})
		}
		members.Data = e.Data
	}
	return json.Marshal(members)
}

// UnmarshalJSON reads an error object; numbers in Data are json.Number.
func (e *Error) UnmarshalJSON(data []byte) error {
	var members struct {
		Code      Code            `json:"code"`
		Message   string          `json:"message"`
		Retryable *bool           `json:"retryable"`
		Data      json.RawMessage `json:"data"`
	}
	if err := json.Unmarshal(data, &members); err != nil {
		return err
	}
	*e = Error{Code: members.Code, Message: members.Message}
	if members.Retryable != nil {
		e.Retryable = *members.Retryable
		e.retryableSet = true
	}
	if len(members.Data) > 0 && string(members.Data) != "null" {
		decoder := json.NewDecoder(bytes.NewReader(members.Data))
		decoder.UseNumber()
		if err := decoder.Decode(&e.Data); err != nil {
			return err
		}
	}
	return nil
}

// NewError is an error with a code and a message.
func NewError(code Code, message string) *Error {
	return &Error{Code: code, Message: message}
}

// Errorf is an error with a code and a formatted message.
func Errorf(code Code, format string, args ...any) *Error {
	return &Error{Code: code, Message: fmt.Sprintf(format, args...)}
}

func (e *Error) Error() string {
	if e == nil {
		return "<nil>"
	}
	return fmt.Sprintf("%s: %s", e.Code, e.Message)
}

// Is matches another *Error with the same code, so that errors.Is(err, &Error{Code: c})
// tests for a code.
func (e *Error) Is(target error) bool {
	other, ok := target.(*Error)
	return ok && e != nil && other != nil && other.Code == e.Code
}

// WithData returns a copy of the error with data[key] set to value.
func (e *Error) WithData(key string, value any) *Error {
	copied := *e
	copied.Data = make(map[string]any, len(e.Data)+1)
	for k, v := range e.Data {
		copied.Data[k] = v
	}
	copied.Data[key] = value
	return &copied
}

// DataString is data[key] when it is a string.
func (e *Error) DataString(key string) string {
	if e == nil {
		return ""
	}
	text, _ := e.Data[key].(string)
	return text
}

// Cause is data.cause decoded as an error, when there is one (`controller_failed`,
// `tool_failed` and `model_failed` carry the error that caused them).
func (e *Error) Cause() *Error {
	if e == nil {
		return nil
	}
	cause, ok := e.Data["cause"]
	if !ok {
		return nil
	}
	data, err := json.Marshal(cause)
	if err != nil {
		return nil
	}
	var decoded Error
	if err := json.Unmarshal(data, &decoded); err != nil || decoded.Code == "" {
		return nil
	}
	return &decoded
}

// CodeOf is the code of the *Error in err's chain, or "" when there is none.
func CodeOf(err error) Code {
	var failure *Error
	if errors.As(err, &failure) {
		return failure.Code
	}
	return ""
}

// IsCode reports whether err's chain holds an *Error with the code.
func IsCode(err error, code Code) bool {
	return CodeOf(err) == code
}

// MaxRetryAfter bounds what RetryAfter returns. A runtime's ownership lease is its lease_ms
// (60 s by default); a longer wait is better spent polling.
const MaxRetryAfter = time.Hour

// RetryAfter is data.retry_after_ms of a conflict error whose data.reason is run_owned
// (sections 4.3 and 10.3, revision 1.4): how long, as the runtime that answered sees it, until
// the lease of the process that owns the run expires, after which a resume can take the run
// over. ok is false for any other error, and when the member is absent (the runtime does not
// know, or it predates revision 1.4) or is not a non-negative integer. The duration is clamped
// to MaxRetryAfter. A runtime may take a run over sooner (it may prove the owner has ended), so
// the value is the longest sensible wait, not the shortest. examples/port waits that long, and
// polls when the member is absent:
//
//	_, err := run.Resume(ctx)
//	if wait, ok := reins.RetryAfter(err); ok {
//		// another process owns the run for at most wait: resume again then
//	}
func RetryAfter(err error) (time.Duration, bool) {
	var failure *Error
	if !IsRunOwned(err) || !errors.As(err, &failure) {
		return 0, false
	}
	var ms float64
	switch value := failure.Data["retry_after_ms"].(type) {
	case json.Number:
		parsed, parseErr := strconv.ParseFloat(string(value), 64)
		if parseErr != nil {
			return 0, false
		}
		ms = parsed
	case float64:
		ms = value
	case int:
		ms = float64(value)
	case int64:
		ms = float64(value)
	default:
		return 0, false
	}
	if ms < 0 || ms != math.Trunc(ms) || math.IsInf(ms, 0) {
		return 0, false
	}
	if ms >= float64(MaxRetryAfter/time.Millisecond) {
		return MaxRetryAfter, true
	}
	return time.Duration(ms) * time.Millisecond, true
}

// IsRunOwned reports whether err is a conflict with data.reason run_owned: another live process
// owns the run (section 10.3); RetryAfter says how long its lease may still last.
func IsRunOwned(err error) bool {
	var failure *Error
	return errors.As(err, &failure) && failure != nil && failure.Code == CodeConflict && failure.Data["reason"] == "run_owned"
}

// asError turns any error into the protocol's error object: an *Error in the chain as it is,
// anything else as `fallback` with the error's text.
func asError(err error, fallback Code) *Error {
	var failure *Error
	if errors.As(err, &failure) && failure != nil && failure.Code != "" {
		return failure
	}
	return &Error{Code: fallback, Message: err.Error()}
}

// ErrClosed is returned (wrapped) by every operation of a client whose connection has ended:
// Close was called, the runtime exited, or the connection broke.
var ErrClosed = errors.New("reins: the connection to the runtime is closed")
