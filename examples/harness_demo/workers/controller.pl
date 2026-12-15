#!/usr/bin/env perl
# Controller worker in Perl, written against the wire protocol alone.
#
# It reads one JSON object per line on standard input and writes one reply per line on
# standard output (protocol/README.md, sections 2, 6 and 13). It uses only modules that
# ship with Perl.
#
#     perl controller.pl [repair|one-pass]
#
# The argument names the reference controller that answers a decide request without a
# `controller` member; the default is `repair`. The worker keeps no state between requests.
#
# Perl has one scalar type for numbers and strings. JSON::PP tells them apart by how a
# value was last used, so this program never uses a received number as a string, and it
# asks `is_number` before it compares.

use strict;
use warnings;
use B ();
use JSON::PP ();

my $VERSION        = 1;
my $MAX_LINE_BYTES = 16 * 1024 * 1024;
my %WORKER         = (name => 'harness-demo-perl', version => '0.1.0');
my @CAPABILITIES   = qw(model tool finish fail);
my $CANNOT_DECIDE  = "cannot decide\n";

# utf8: lines are UTF-8 bytes in both directions. canonical: member names are written in
# sorted order, so that equal replies are equal lines.
my $json = JSON::PP->new->utf8->canonical->allow_nonref;

sub is_object { return ref($_[0]) eq 'HASH' }

sub is_number {
    my ($value) = @_;
    return 0 if !defined $value || ref $value;
    my $flags = B::svref_2object(\$value)->FLAGS;
    return ($flags & (B::SVp_IOK | B::SVp_NOK)) && !($flags & B::SVp_POK) ? 1 : 0;
}

sub is_string {
    my ($value) = @_;
    return defined $value && !ref $value && !is_number($value) ? 1 : 0;
}

sub is_true {
    my ($value) = @_;
    return JSON::PP::is_bool($value) && $value ? 1 : 0;
}

# A member that is absent reads as null, as does a member of something that is not an object.
sub get {
    my ($value, $name) = @_;
    return is_object($value) ? $value->{$name} : undef;
}

sub number_text {
    my ($value) = @_;
    return $json->encode($value) unless is_number($value);
    my $copy = 0 + $value;    # the copy, not the received value, is turned into text
    return "$copy";
}

sub blocked {
    my ($state, $event) = @_;
    my %error = (code => 'blocked', message => "$event->{type} action failed", data => { cause => $event->{error} });
    return ($state, { type => 'fail', error => \%error });
}

sub repair {
    my ($input, $state, $event) = @_;
    return blocked($state, $event) if exists $event->{error};
    my $kind = $event->{type};
    my $task = get($input, 'task');
    if ($kind eq 'start') {
        return ({ attempt => 1 }, { type => 'model', name => 'coder', args => { task => $task } });
    }
    if ($kind eq 'model') {
        my $patch = get($event->{value}, 'patch');
        return ({ %$state, patch => $patch }, { type => 'tool', name => 'check_patch', args => { patch => $patch } });
    }
    if ($kind eq 'tool') {
        my $report  = $event->{value};
        my $attempt = $state->{attempt};
        if (is_true(get($report, 'passed'))) {
            return ($state, { type => 'finish', output => { patch => $state->{patch}, attempts => $attempt } });
        }
        my $failure = get($report, 'failure');
        my $limit   = get($input, 'max_attempts');
        if (is_number($attempt) && is_number($limit) && $attempt < $limit) {
            my %args = (task => $task, feedback => $failure);
            return ({ attempt => $attempt + 1 }, { type => 'model', name => 'coder', args => \%args });
        }
        my $message = 'check_patch still fails after ' . number_text($attempt) . ' attempts';
        my %error = (code => 'blocked', message => $message, data => { failure => $failure });
        return ($state, { type => 'fail', error => \%error });
    }
    die $CANNOT_DECIDE;
}

sub one_pass {
    my ($input, $state, $event) = @_;
    return blocked($state, $event) if exists $event->{error};
    my $kind = $event->{type};
    if ($kind eq 'start') {
        return ({ attempt => 1 }, { type => 'model', name => 'coder', args => { task => get($input, 'task') } });
    }
    if ($kind eq 'model') {
        return ($state, { type => 'finish', output => $event->{value} });
    }
    die $CANNOT_DECIDE;
}

my @CONTROLLER_NAMES = ('repair', 'one-pass');
my %CONTROLLERS      = ('repair' => \&repair, 'one-pass' => \&one_pass);

sub error {
    my ($id, $code, $message, $data) = @_;
    my %body = (code => $code, message => $message);
    $body{data} = $data if $data && %$data;
    return { v => $VERSION, id => $id, error => \%body };
}

sub decide {
    my ($message, $default) = @_;
    my $id = $message->{id};
    my ($state, $event) = ($message->{state}, $message->{event});
    return error($id, 'invalid_message', 'state is not an object', { path => '/state' }) unless is_object($state);
    return error($id, 'invalid_message', 'event is not an object', { path => '/event' }) unless is_object($event);
    return error($id, 'invalid_message', 'the event has no type', { path => '/event/type' })
        unless is_string($event->{type});
    return error($id, 'invalid_message', 'the request has no input', { path => '/input' })
        unless exists $message->{input};
    my $name = exists $message->{controller} ? $message->{controller} : $default;
    my $controller = is_string($name) ? $CONTROLLERS{$name} : undef;
    return error($id, 'not_found', 'this worker provides no such controller', { controller => $name })
        unless $controller;
    my ($next_state, $action) = eval { $controller->($message->{input}, $state, $event) };
    if ($@) {
        die $@ unless $@ eq $CANNOT_DECIDE;
        return error($id, 'internal', 'the controller has no rule for this event');
    }
    return { v => $VERSION, id => $id, state => $next_state, action => $action };
}

sub hello {
    my ($message) = @_;
    my ($low, $high) = (get($message->{protocol}, 'min'), get($message->{protocol}, 'max'));
    unless (is_number($low) && is_number($high) && $low <= $VERSION && $VERSION <= $high) {
        my %data = (supported => { min => $VERSION, max => $VERSION });
        return error($message->{id}, 'unsupported_version', 'this worker speaks protocol version 1', \%data);
    }
    my %result = (
        protocol     => $VERSION,
        worker       => \%WORKER,
        capabilities => \@CAPABILITIES,
        provides     => { controllers => [ map { { name => $_ } } @CONTROLLER_NAMES ] },
    );
    return { v => $VERSION, id => $message->{id}, result => \%result };
}

# The reply to one message, or undef when the message is not answered.
sub handle {
    my ($message, $default) = @_;
    my $id      = $message->{id};
    my $version = $message->{v};
    unless (is_number($version) && $version == $VERSION) {
        my %data = (supported => { min => $VERSION, max => $VERSION });
        $data{received} = $version if exists $message->{v};
        return error($id, 'unsupported_version', 'this worker speaks protocol version 1', \%data);
    }
    unless (exists $message->{op}) {
        return decide($message, $default) if exists $message->{event};
        return error($id, 'invalid_message', 'the message has neither op nor event', { path => '/op' });
    }
    my $op = $message->{op};
    if (is_string($op)) {
        return decide($message, $default) if $op eq 'decide';
        return hello($message)            if $op eq 'hello';
        return undef                      if $op eq 'cancel';
        if ($op eq 'invoke') {
            my $data = exists $message->{capability} ? { capability => $message->{capability} } : undef;
            return error($id, 'unsupported_capability', 'this worker provides no adapters', $data);
        }
    }
    return error($id, 'unsupported_op', 'this worker does not know the operation', { op => $op });
}

sub ignore {
    my ($reason) = @_;
    $reason =~ s/\s+\z//;
    print STDERR "controller.pl: line ignored: $reason\n";
    return;
}

# `$line` holds the bytes of one line, with or without its line feed.
sub receive {
    my ($line, $default) = @_;
    return if $line =~ /\A[ \t\r\n]*\z/;
    return ignore('it starts with a byte order mark') if substr($line, 0, 3) eq "\xEF\xBB\xBF";
    my $message = eval { $json->decode($line) };
    return ignore("it is not a JSON text ($@)") if $@;
    return ignore('it is not a JSON object')      unless is_object($message);
    return ignore('the message has no string id') unless is_string($message->{id});
    my $reply = handle($message, $default);
    print STDOUT $json->encode($reply), "\n" if defined $reply;
    return;
}

# Standard input is split on the line feed byte only. A line longer than the limit is
# dropped as it arrives, so the worker never holds more than one legal line.
sub main {
    my $default = @ARGV ? $ARGV[0] : 'repair';
    binmode STDIN;
    binmode STDOUT;
    STDOUT->autoflush(1);
    my ($buffer, $dropping) = ('', 0);
    while (1) {
        my $count = sysread(STDIN, my $chunk, 65536);
        die "controller.pl: cannot read standard input: $!\n" unless defined $count;
        last if $count == 0;
        $buffer .= $chunk;
        while ((my $end = index($buffer, "\n")) >= 0) {
            my $line = substr($buffer, 0, $end + 1, '');
            if ($dropping) {
                $dropping = 0;
            }
            elsif (length($line) > $MAX_LINE_BYTES) {
                ignore('it is longer than 16 MiB');
            }
            else {
                receive($line, $default);
            }
        }
        if (length($buffer) >= $MAX_LINE_BYTES) {
            ignore('it is longer than 16 MiB') unless $dropping;
            ($buffer, $dropping) = ('', 1);
        }
    }
    receive($buffer, $default) if length($buffer) && !$dropping;
    return;
}

main();
