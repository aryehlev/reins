package reins

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime"
	"net"
	"net/http"
	"net/url"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// ErrTransport is wrapped by the error of an operation over HTTP that got no protocol answer
// (protocol section 11.3): the connection failed or closed, the request timed out, or the answer
// was not one the protocol defines (a status the section does not use, a body that is not
// application/json, a status that does not belong to the error code it carries). The outcome
// of the operation is then unknown, exactly as for a lost reply on a pipe: repeat it under the
// rules of section 10.3. The client stays usable.
var ErrTransport = errors.New("reins: HTTP transport failure")

// HTTPOptions configure a client of a runtime's HTTP endpoint (ConnectHTTP).
type HTTPOptions struct {
	// Host names this program in the announcement of its remote worker. Empty means
	// {"reins-go", Version}.
	Host PeerInfo
	// Capabilities are announced for the remote worker that serves Controllers. Nil means
	// AllCapabilities narrowed to what every served controller that declares its capabilities
	// handles, as for Connect, and the worker capabilities provide and artifacts (revision
	// 1.4): artifacts lets the served handlers create and read artifacts with the lease steps
	// (ArtifactsFrom). A list given here is announced as it is, with those two only when it
	// names them; the announcement adds durable_leases, policies when it serves policies, and
	// provide when it serves what only provide permits.
	Capabilities []string

	// Controllers, Tools, Models and Policies are served over the remote-worker lease protocol
	// (protocol section 11.6) as the remote worker named Worker: an HTTP request cannot carry
	// requests from the runtime to the host, so the client announces them, leases the requests
	// addressed to them and answers each with the same handler code as on a pipe. Policies are
	// served only when the runtime lists the worker capability policies (revision 1.4): the
	// first announcement lists the capability without them, and a second one lists them once the
	// response lists the capability. A run names such a policy WorkerPolicy(Worker, name); Start
	// does not rewrite a HostPolicy, which the runtime refuses over HTTP.
	Controllers map[string]Controller
	Tools       []Tool
	Models      map[string]Model
	Policies    map[string]Policy
	// ContextBuilders and Observers are served as the remote worker too (section 7.9, revision
	// 1.4), when the runtime lists the worker capability provide: the first announcement lists
	// the capability without them, and a second one lists them, with the capabilities of the
	// controllers that declare theirs (CapabilityDeclarer) and the chat features of the models
	// that declare theirs (FeatureDeclarer), once the response lists it. Client.Update changes
	// what the remote worker serves and announces again.
	ContextBuilders map[string]ContextBuilder
	Observers       map[string]Observer
	// Worker is the remote worker name the served handlers are announced as. It is required
	// when anything is served, and the token's principal must be allowed to serve it (the
	// runtime's http.principals.<p>.workers). With a Worker, ConnectHTTP announces it even when
	// nothing is served: Hello then reports the runtime's answer.
	Worker string
	// Leases bounds how many leased requests are handled at once. Zero means 16.
	Leases int

	// HTTPClient sends the requests. Nil means a client of its own with keep-alive connections,
	// which Close closes. The client uses a copy of the one given here whose CheckRedirect never
	// follows a redirect: every request carries the token, and a redirect is not an answer of
	// the protocol (it fails with ErrTransport).
	HTTPClient *http.Client
	// RequestTimeout bounds how long a request may take beyond the wait it asks for (wait_ms).
	// Zero means 2 minutes.
	RequestTimeout time.Duration
	// StreamIdleTimeout is how long an event stream may be silent before it is taken to be dead
	// and reconnected (section 11.5). Zero means 45 seconds.
	StreamIdleTimeout time.Duration
	// ReconnectTimeout is how long an event stream, or the lease loop of the served handlers,
	// keeps trying to reach an endpoint that does not answer before it gives up. Zero means one
	// minute. An event stream that gives up ends with an error that wraps ErrTransport; the
	// lease loop logs and keeps trying, more slowly.
	ReconnectTimeout time.Duration
	// ShutdownTimeout bounds how long Close waits for the handlers of leased requests to return
	// after their contexts were cancelled. Zero means 10 seconds.
	ShutdownTimeout time.Duration

	// Logf receives the binding's diagnostics. It never receives the token. Nil discards them.
	Logf func(format string, args ...any)
}

// tokenPattern is b64token of RFC 6750, at least 32 and at most 1024 characters (section 11.2).
var tokenPattern = regexp.MustCompile(`^[A-Za-z0-9\-._~+/]+=*$`)

// ConnectHTTP returns a client of the HTTP endpoint at endpoint, for example
// "http://127.0.0.1:8411" (a loopback address) or "https://reins.example/" (any other host only
// over TLS), authenticating every request with the bearer token (section 11.2). The token is never
// logged and never appears in an error.
//
// The client has every host operation of Client. There is no hello for hosts, so nothing is sent
// until the first operation, unless opts serve controllers, tools, models or policies: they are
// then announced as the remote worker opts.Worker before ConnectHTTP returns, and a loop leases
// the requests addressed to them (section 11.6). Start rewrites a run configuration that names
// what the client serves: a controller of kind "host" becomes the remote worker's controller,
// and opts.Worker gets an entry of kind "remote" in its workers. A policy is not rewritten: a run
// names one that the client serves as WorkerPolicy(opts.Worker, name).
func ConnectHTTP(ctx context.Context, endpoint, token string, opts HTTPOptions) (*Client, error) {
	base, err := parseEndpoint(endpoint)
	if err != nil {
		return nil, err
	}
	if len(token) < 32 || len(token) > 1024 || !tokenPattern.MatchString(token) {
		return nil, errors.New("reins: the token must be 32 to 1024 characters of RFC 6750 b64token (A-Z a-z 0-9 - . _ ~ + / and trailing =)")
	}
	serving := len(opts.Controllers) > 0 || len(opts.Tools) > 0 || len(opts.Models) > 0 || len(opts.Policies) > 0 ||
		len(opts.ContextBuilders) > 0 || len(opts.Observers) > 0
	if (serving || opts.Worker != "") && !namePattern.MatchString(opts.Worker) {
		return nil, fmt.Errorf("reins: serving controllers, tools, models or policies over HTTP needs HTTPOptions.Worker, a remote worker name the token's principal may serve; %q is not a name", opts.Worker)
	}
	// The token goes with every request; a redirect is not a protocol answer and is never
	// followed, whatever the CheckRedirect of a client the caller gives.
	noRedirects := func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }
	var client *http.Client
	owned := false
	if opts.HTTPClient != nil {
		copied := *opts.HTTPClient
		copied.CheckRedirect = noRedirects
		client = &copied
	} else {
		owned = true
		client = &http.Client{
			Transport: &http.Transport{
				Proxy:               http.ProxyFromEnvironment,
				DialContext:         (&net.Dialer{Timeout: 10 * time.Second, KeepAlive: 30 * time.Second}).DialContext,
				MaxIdleConns:        32,
				MaxIdleConnsPerHost: 16,
				IdleConnTimeout:     20 * time.Second,
				TLSHandshakeTimeout: 10 * time.Second,
				ForceAttemptHTTP2:   false,
			},
			CheckRedirect: noRedirects,
		}
	}
	h := &httpConn{
		base:      base,
		auth:      "Bearer " + token,
		client:    client,
		owned:     owned,
		validator: schema.Default(),
		opts:      opts,
	}
	if h.opts.RequestTimeout <= 0 {
		h.opts.RequestTimeout = 2 * time.Minute
	}
	if h.opts.StreamIdleTimeout <= 0 {
		h.opts.StreamIdleTimeout = 45 * time.Second
	}
	if h.opts.ReconnectTimeout <= 0 {
		h.opts.ReconnectTimeout = time.Minute
	}
	if h.opts.ShutdownTimeout <= 0 {
		h.opts.ShutdownTimeout = 10 * time.Second
	}
	if h.opts.Leases <= 0 {
		h.opts.Leases = 16
	}
	c := &Client{
		opts:       Options{Logf: opts.Logf, ShutdownTimeout: h.opts.ShutdownTimeout},
		validator:  h.validator,
		calls:      map[string]*pending{},
		subs:       map[string]*Subscription{},
		inbound:    map[string]*inbound{},
		done:       make(chan struct{}),
		readerDone: make(chan struct{}),
		updates:    make(chan struct{}, 1),
		http:       h,
	}
	close(c.readerDone)
	c.ctx, c.cancel = context.WithCancel(context.Background())
	h.owner = c
	h.serving = serving
	if serving || opts.Worker != "" {
		if err := h.serve(ctx); err != nil {
			c.fail(fmt.Errorf("%w: connecting failed", ErrClosed))
			h.shutdown()
			return nil, err
		}
	}
	return c, nil
}

// parseEndpoint checks the endpoint URL: http to a loopback address, or https; no user
// information, query or fragment. A path is kept as a prefix of every request path.
func parseEndpoint(endpoint string) (*url.URL, error) {
	base, err := url.Parse(endpoint)
	if err != nil {
		return nil, fmt.Errorf("reins: the endpoint %q is not a URL: %v", endpoint, err)
	}
	if base.Scheme != "http" && base.Scheme != "https" {
		return nil, fmt.Errorf("reins: the endpoint %q is not an http or https URL", endpoint)
	}
	if base.Host == "" || base.User != nil || base.RawQuery != "" || base.Fragment != "" || base.Opaque != "" {
		return nil, fmt.Errorf("reins: the endpoint %q must be scheme://host[:port][/path], without user information, query or fragment", endpoint)
	}
	if base.Scheme == "http" && !loopbackHost(base.Hostname()) {
		return nil, fmt.Errorf("reins: the endpoint %q is plain HTTP to a host that is not a loopback address; requests carry a bearer token and must use TLS (protocol section 11.1)", endpoint)
	}
	base.Path = strings.TrimSuffix(base.Path, "/")
	base.RawPath = ""
	return base, nil
}

func loopbackHost(host string) bool {
	if strings.EqualFold(host, "localhost") {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// httpConn is the HTTP side of a Client.
type httpConn struct {
	base      *url.URL
	auth      string
	client    *http.Client
	owned     bool
	validator *schema.Validator
	opts      HTTPOptions
	owner     *Client

	mu sync.Mutex
	// waitsNotBefore: a waiting request (wait_ms) is not sent before this time (Retry-After of a
	// principal at its limit of concurrent waits, section 11.4).
	waitsNotBefore time.Time
	nextSub        uint64
	streams        map[string]*sseStream
	// ended holds the IDs of the last maxEndedStreams event streams that ended or were
	// unsubscribed, in endedOrder: Unsubscribe of one succeeds, as on a pipe (section 8.5).
	ended      map[string]struct{}
	endedOrder []string

	lease   *leaser
	serving bool
}

// segment percent-encodes one path parameter (section 11.3): every byte outside
// A-Z a-z 0-9 - . _ ~, with upper-case hex digits. A segment made only of dots is encoded
// completely, so that nothing between the client and the server takes it for "." or "..".
func segment(value string) string {
	onlyDots := value != "" && strings.Trim(value, ".") == ""
	var out strings.Builder
	for index := 0; index < len(value); index++ {
		b := value[index]
		unreserved := b >= 'A' && b <= 'Z' || b >= 'a' && b <= 'z' || b >= '0' && b <= '9' ||
			b == '-' || b == '_' || b == '~' || (b == '.' && !onlyDots)
		if unreserved {
			out.WriteByte(b)
		} else {
			fmt.Fprintf(&out, "%%%02X", b)
		}
	}
	return out.String()
}

// httpRequest is one request of the binding.
type httpRequest struct {
	method string
	path   string // already encoded, without the endpoint's prefix
	query  [][2]string
	body   []byte // nil: no body
	accept string
	header map[string]string
	// wait is the wait_ms the request asks for: the request may take that much longer.
	wait time.Duration
	// waiting marks events, result and lease with a wait.
	waiting bool
}

// httpAnswer is a protocol answer: status, headers and body.
type httpAnswer struct {
	status int
	header http.Header
	body   []byte
	// received is when the status line and the headers arrived. A lease's expires_in_ms counts
	// from the response (section 11.6), so its time runs from then, not from when its body has
	// been read and checked.
	received time.Time
}

// statusOf is the HTTP status of an error code (section 11.1).
func statusOf(code Code) int {
	switch code {
	case CodeInvalidMessage, CodeUnsupportedVersion, CodeUnsupportedOp, CodeUnsupportedAction, CodeUnsupportedCapability:
		return http.StatusBadRequest
	case CodeUnauthorized:
		return http.StatusUnauthorized
	case CodeNotFound:
		return http.StatusNotFound
	case CodeConflict, CodeStaleRevision, CodeRequestNotPending, CodeAlreadyResolved, CodeMismatchedReply, CodeCancelled:
		return http.StatusConflict
	case CodeLeaseExpired:
		return http.StatusGone
	case CodeValidationFailed, CodeIsolationUnavailable:
		return http.StatusUnprocessableEntity
	case CodeDeadlineExceeded:
		return http.StatusGatewayTimeout
	}
	return http.StatusInternalServerError
}

// errorStatuses are the statuses of section 11.1 that carry an ErrorBody.
var errorStatuses = map[int]bool{400: true, 401: true, 404: true, 409: true, 410: true, 422: true, 500: true, 504: true}

func (h *httpConn) logf(format string, args ...any) {
	if h.opts.Logf != nil {
		h.opts.Logf(format, args...)
	}
}

func transportError(what string, format string, args ...any) error {
	return fmt.Errorf("%w: %s: %s", ErrTransport, what, fmt.Sprintf(format, args...))
}

// send makes one HTTP request and returns its answer: a 2xx answer, or a protocol error (an
// *Error) for an error status, or a transport error. A refused request (500 internal,
// too_many_requests) is sent again after its Retry-After while ctx allows, at most 5 times: it
// was refused before it was executed. A Retry-After longer than RequestTimeout is not waited
// for: the refusal is the answer (section 11.7 forbids sending the request sooner).
func (h *httpConn) send(ctx context.Context, request httpRequest) (httpAnswer, error) {
	for attempt := 0; ; attempt++ {
		if request.waiting {
			if err := h.waitTurn(ctx); err != nil {
				return httpAnswer{}, err
			}
		}
		answer, err := h.sendOnce(ctx, request)
		if request.waiting && answer.header != nil {
			if delay, ok := retryAfter(answer.header); ok {
				h.mu.Lock()
				if until := time.Now().Add(delay); until.After(h.waitsNotBefore) {
					h.waitsNotBefore = until
				}
				h.mu.Unlock()
			}
		}
		var failure *Error
		if attempt < 5 && errors.As(err, &failure) && failure.Code == CodeInternal && failure.Retryable &&
			failure.Data["reason"] == "too_many_requests" {
			delay, ok := retryAfter(answer.header)
			if !ok {
				delay = time.Second
			}
			if delay > h.opts.RequestTimeout {
				return answer, err
			}
			if sleepCtx(ctx, delay) != nil {
				return answer, err
			}
			continue
		}
		return answer, err
	}
}

// waitTurn waits until a waiting request may be sent.
func (h *httpConn) waitTurn(ctx context.Context) error {
	h.mu.Lock()
	until := h.waitsNotBefore
	h.mu.Unlock()
	if delay := time.Until(until); delay > 0 {
		return sleepCtx(ctx, delay)
	}
	return nil
}

func sleepCtx(ctx context.Context, delay time.Duration) error {
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-timer.C:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// retryAfter is the delay of a Retry-After header in seconds (section 11.7).
func retryAfter(header http.Header) (time.Duration, bool) {
	value := strings.TrimSpace(header.Get("Retry-After"))
	if value == "" {
		return 0, false
	}
	seconds, err := strconv.ParseUint(value, 10, 31)
	if err != nil {
		return 0, false
	}
	if seconds < 1 {
		seconds = 1
	}
	return time.Duration(seconds) * time.Second, true
}

func (h *httpConn) newRequest(ctx context.Context, request httpRequest) (*http.Request, error) {
	// request.path is percent-encoded already (segment): the request line carries it as it is,
	// in origin form (RFC 9112 section 3.2.1), with the endpoint's own path as a prefix.
	escaped := h.base.EscapedPath() + request.path
	decoded, err := url.PathUnescape(escaped)
	if err != nil {
		return nil, err
	}
	target := url.URL{Scheme: h.base.Scheme, Host: h.base.Host, Path: decoded, RawPath: escaped}
	if len(request.query) > 0 {
		parts := make([]string, 0, len(request.query))
		for _, pair := range request.query {
			parts = append(parts, pair[0]+"="+pair[1])
		}
		target.RawQuery = strings.Join(parts, "&")
	}
	if target.EscapedPath() != escaped {
		return nil, fmt.Errorf("the path %q cannot be sent as it is", escaped)
	}
	var body io.Reader
	if request.body != nil {
		body = bytes.NewReader(request.body)
	}
	req, err := http.NewRequestWithContext(ctx, request.method, "", body)
	if err != nil {
		return nil, err
	}
	req.URL = &target
	req.Host = target.Host
	req.Header.Set("Authorization", h.auth)
	accept := request.accept
	if accept == "" {
		accept = "application/json"
	}
	req.Header.Set("Accept", accept)
	if request.body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	for name, value := range request.header {
		req.Header.Set(name, value)
	}
	return req, nil
}

func (h *httpConn) sendOnce(ctx context.Context, request httpRequest) (httpAnswer, error) {
	what := request.method + " " + request.path
	ctx, cancel := context.WithTimeout(ctx, request.wait+h.opts.RequestTimeout)
	defer cancel()
	stop := context.AfterFunc(h.owner.ctx, cancel)
	defer stop()
	req, err := h.newRequest(ctx, request)
	if err != nil {
		return httpAnswer{}, transportError(what, "the request cannot be made: %v", err)
	}
	response, err := h.client.Do(req)
	if err != nil {
		return httpAnswer{}, h.requestFailure(ctx, what, err)
	}
	received := time.Now()
	defer response.Body.Close()
	body, err := io.ReadAll(io.LimitReader(response.Body, jsonx.MaxLine+1))
	if err != nil {
		return httpAnswer{}, h.requestFailure(ctx, what, err)
	}
	answer := httpAnswer{status: response.StatusCode, header: response.Header, body: body, received: received}
	if len(body) > jsonx.MaxLine {
		return answer, transportError(what, "the answer is longer than %d bytes", jsonx.MaxLine)
	}
	return answer, h.classify(what, answer)
}

// requestFailure is the error of a request that got no answer: the client's own closing, the
// caller's context, or a transport failure.
func (h *httpConn) requestFailure(ctx context.Context, what string, err error) error {
	if h.owner.ctx.Err() != nil {
		return h.owner.closedErr()
	}
	if ctx.Err() != nil && errors.Is(err, context.DeadlineExceeded) {
		// Either the caller's deadline or the request's own timeout.
		return fmt.Errorf("%w: %s: no answer in time: %w", ErrTransport, what, context.DeadlineExceeded)
	}
	if errors.Is(err, context.Canceled) {
		return err
	}
	return transportError(what, "%v", unwrapURLError(err))
}

func unwrapURLError(err error) error {
	var urlError *url.Error
	if errors.As(err, &urlError) {
		return urlError.Err
	}
	return err
}

// classify checks an answer (section 11.3): 200 and 204 are answers, an error status with an
// ErrorBody whose code has that status is the protocol error, anything else is a transport
// failure.
func (h *httpConn) classify(what string, answer httpAnswer) error {
	switch {
	case answer.status == http.StatusNoContent:
		if len(answer.body) != 0 {
			return transportError(what, "a 204 answer with a body")
		}
		return nil
	case answer.status == http.StatusOK:
		if answer.header.Get("Content-Type") != "" && !jsonType(answer.header.Get("Content-Type")) {
			if mediaType(answer.header.Get("Content-Type")) == "text/event-stream" {
				return nil
			}
			return transportError(what, "a 200 answer of type %q", answer.header.Get("Content-Type"))
		}
		return nil
	case errorStatuses[answer.status]:
		if !jsonType(answer.header.Get("Content-Type")) {
			return transportError(what, "HTTP %d without a protocol body (%q)", answer.status, answer.header.Get("Content-Type"))
		}
		failure, err := h.errorBody(answer.body)
		if err != nil {
			return transportError(what, "HTTP %d: %v", answer.status, err)
		}
		if statusOf(failure.Code) != answer.status {
			return transportError(what, "HTTP %d carries the code %s, whose status is %d", answer.status, failure.Code, statusOf(failure.Code))
		}
		return failure
	default:
		return transportError(what, "HTTP %d is not an answer of the protocol", answer.status)
	}
}

// errorBody parses and validates an ErrorBody.
func (h *httpConn) errorBody(body []byte) (*Error, error) {
	message, err := jsonx.ParseMessage(body)
	if err != nil {
		return nil, err
	}
	if err := h.validator.Validate(schema.Def("common.schema.json", "ErrorBody"), message); err != nil {
		return nil, fmt.Errorf("the error body does not validate: %w", err)
	}
	var decoded struct {
		Error *Error `json:"error"`
	}
	if err := json.Unmarshal(body, &decoded); err != nil || decoded.Error == nil {
		return nil, fmt.Errorf("the error body cannot be decoded: %v", err)
	}
	token := strings.TrimPrefix(h.auth, "Bearer ")
	decoded.Error.Message = strings.ReplaceAll(decoded.Error.Message, token, redactedToken)
	if data, ok := redactToken(decoded.Error.Data, token).(map[string]any); ok {
		decoded.Error.Data = data
	}
	return decoded.Error, nil
}

// redactedToken stands for the client's token wherever a server put it into an error.
const redactedToken = "[token]"

// redactToken is value with the token replaced in every string and member name: a server or a
// proxy that echoes the request must not put the token into an error the client returns.
func redactToken(value any, token string) any {
	switch value := value.(type) {
	case string:
		return strings.ReplaceAll(value, token, redactedToken)
	case map[string]any:
		if value == nil {
			return value
		}
		out := make(map[string]any, len(value))
		for name, member := range value {
			out[strings.ReplaceAll(name, token, redactedToken)] = redactToken(member, token)
		}
		return out
	case []any:
		out := make([]any, len(value))
		for index, item := range value {
			out[index] = redactToken(item, token)
		}
		return out
	}
	return value
}

func mediaType(contentType string) string {
	parsed, _, err := mime.ParseMediaType(contentType)
	if err != nil {
		return ""
	}
	return strings.ToLower(parsed)
}

func jsonType(contentType string) bool {
	parsed, params, err := mime.ParseMediaType(contentType)
	if err != nil || !strings.EqualFold(parsed, "application/json") {
		return false
	}
	charset, has := params["charset"]
	return !has || strings.EqualFold(charset, "utf-8")
}

// result parses the body of a 200 answer and validates it: a host operation's result against
// the reply definition of the operation (the result in a reply envelope, as on a pipe), anything
// else against its own definition ("adapter.schema.json#/$defs/Lease", ...).
func (h *httpConn) result(what, definition string, answer httpAnswer) (json.RawMessage, error) {
	if _, err := h.resultMessage(what, definition, answer); err != nil {
		return nil, err
	}
	return answer.body, nil
}

// resultMessage checks a 200 answer as result does, and returns it parsed.
func (h *httpConn) resultMessage(what, definition string, answer httpAnswer) (map[string]any, error) {
	if !jsonType(answer.header.Get("Content-Type")) {
		return nil, transportError(what, "a 200 answer of type %q", answer.header.Get("Content-Type"))
	}
	result, err := jsonx.ParseMessage(answer.body)
	if err != nil {
		return nil, &Error{Code: CodeInvalidMessage, Message: fmt.Sprintf("the answer to %s is not a JSON object: %v", what, err)}
	}
	var value any = result
	if !strings.Contains(definition, "#") {
		value = map[string]any{"v": json.Number("1"), "id": "http", "result": result}
		definition = schema.Def("host.schema.json", definition)
	}
	if err := h.validator.Validate(definition, value); err != nil {
		return nil, invalid(fmt.Errorf("the answer to %s does not validate: %w", what, err))
	}
	return result, nil
}

// do maps a host operation onto its HTTP request (section 11.4) and decodes its result into out.
func (h *httpConn) do(ctx context.Context, op string, wire any, out any, sub *Subscription) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := h.owner.Err(); err != nil {
		return err
	}
	params, err := members(wire)
	if err != nil {
		return err
	}
	switch op {
	case "subscribe":
		return h.subscribe(ctx, sub, params)
	case "unsubscribe":
		id, _ := params["sub"].(string)
		return h.unsubscribe(id)
	case "hello":
		return &Error{Code: CodeUnsupportedOp, Message: "there is no hello for hosts over HTTP (protocol section 11.1)", Data: map[string]any{"op": "hello"}}
	}
	request, err := hostRequest(op, params)
	if err != nil {
		return err
	}
	// A client that announced a remote worker serving nothing at first serves what Update adds.
	if op == "start" && (h.serving || h.lease != nil && h.lease.served.servesAny()) {
		request.body, err = h.rewriteStart(request.body)
		if err != nil {
			return err
		}
	}
	answer, err := h.send(ctx, request)
	if err != nil {
		return err
	}
	if answer.status != http.StatusOK {
		return transportError(request.method+" "+request.path, "HTTP %d is not an answer of %s", answer.status, op)
	}
	body, err := h.result(request.method+" "+request.path, replyDefinitions[op], answer)
	if err != nil {
		return err
	}
	return decodeOutcome(replyOutcome{result: body}, out)
}

// hostRequest is the HTTP request of a host operation: path parameters out of params, the
// other members in the query (GET) or the body (POST).
func hostRequest(op string, params map[string]any) (httpRequest, error) {
	run, _ := params["run"].(string)
	runPath := "/v1/runs/" + segment(run)
	rest := map[string]any{}
	for name, value := range params {
		rest[name] = value
	}
	delete(rest, "run")
	var request httpRequest
	switch op {
	case "start":
		request = httpRequest{method: http.MethodPost, path: "/v1/runs"}
		rest = params
	case "events":
		request = httpRequest{method: http.MethodGet, path: runPath + "/events"}
	case "signal":
		request = httpRequest{method: http.MethodPost, path: runPath + "/signal"}
	case "resolve":
		requestID, _ := params["request"].(string)
		delete(rest, "request")
		request = httpRequest{method: http.MethodPost, path: runPath + "/requests/" + segment(requestID) + "/resolve"}
	case "cancel":
		request = httpRequest{method: http.MethodPost, path: runPath + "/cancel"}
	case "resume":
		request = httpRequest{method: http.MethodPost, path: runPath + "/resume"}
	case "result":
		request = httpRequest{method: http.MethodGet, path: runPath + "/result"}
	case "artifact":
		ref, _ := params["ref"].(string)
		delete(rest, "ref")
		request = httpRequest{method: http.MethodGet, path: runPath + "/artifacts/" + segment(ref)}
	default:
		return httpRequest{}, &Error{Code: CodeUnsupportedOp, Message: fmt.Sprintf("the operation %s has no HTTP request", op), Data: map[string]any{"op": op}}
	}
	if request.method == http.MethodGet {
		for _, name := range []string{"after", "limit", "wait_ms", "offset"} {
			value, ok := rest[name]
			if !ok {
				continue
			}
			number, err := queryInteger(value)
			if err != nil {
				return httpRequest{}, &Error{Code: CodeInvalidMessage, Message: fmt.Sprintf("%s: %v", name, err), Data: map[string]any{"path": "/" + name}}
			}
			request.query = append(request.query, [2]string{name, number})
			if name == "wait_ms" {
				ms, _ := strconv.ParseInt(number, 10, 64)
				request.wait = time.Duration(ms) * time.Millisecond
				request.waiting = ms > 0
			}
			delete(rest, name)
		}
		if len(rest) > 0 {
			return httpRequest{}, fmt.Errorf("reins: the members %v of %s have no place in its HTTP request", sortedNames(rest), op)
		}
		return request, nil
	}
	if len(rest) > 0 || op == "start" || op == "signal" || op == "resolve" {
		body, err := encodeBody(rest)
		if err != nil {
			return httpRequest{}, err
		}
		request.body = body
	}
	return request, nil
}

func sortedNames(members map[string]any) []string {
	names := make([]string, 0, len(members))
	for name := range members {
		names = append(names, name)
	}
	sort.Strings(names)
	return names
}

// members is the JSON object of an operation's params.
func members(wire any) (map[string]any, error) {
	encoded, err := encodeBody(wire)
	if err != nil {
		return nil, err
	}
	decoder := json.NewDecoder(bytes.NewReader(encoded))
	decoder.UseNumber()
	var params map[string]any
	if err := decoder.Decode(&params); err != nil {
		return nil, fmt.Errorf("reins: the params are not a JSON object: %w", err)
	}
	return params, nil
}

// queryInteger writes an integer query parameter: decimal, no sign, no leading zeros, at most
// 2^53-1 (section 11.3).
func queryInteger(value any) (string, error) {
	var number int64
	switch value := value.(type) {
	case int:
		number = int64(value)
	case int64:
		number = value
	case json.Number:
		parsed, err := value.Int64()
		if err != nil {
			return "", fmt.Errorf("%v is not an integer", value)
		}
		number = parsed
	default:
		return "", fmt.Errorf("%v is not an integer", value)
	}
	if number < 0 || number > 1<<53-1 {
		return "", fmt.Errorf("%d is outside 0 to 2^53-1", number)
	}
	return strconv.FormatInt(number, 10), nil
}

// encodeBody encodes a request body; more than 16 MiB is refused before it is sent.
func encodeBody(value any) ([]byte, error) {
	var buffer bytes.Buffer
	encoder := json.NewEncoder(&buffer)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return nil, fmt.Errorf("reins: the body cannot be encoded: %w", err)
	}
	if buffer.Len() > jsonx.MaxLine {
		return nil, &Error{
			Code: CodeInvalidMessage,
			Message: fmt.Sprintf("the body needs %d bytes, more than the %d a request may hold; "+
				"larger content travels as an artifact", buffer.Len(), jsonx.MaxLine),
			Data: map[string]any{"reason": "too_large", "limit": jsonx.MaxLine},
		}
	}
	return bytes.TrimSuffix(buffer.Bytes(), []byte{'\n'}), nil
}

// rewriteStart maps the parts of a start body that name what this client serves onto its
// remote worker (protocol section 11.6): a controller of kind host becomes {"kind": "worker",
// "worker": W, "name": ...}, and workers gets {W: {"kind": "remote"}} unless it names W already.
// A policy of kind host is sent as it is, and the runtime refuses it (section 11.4): a run names a
// policy the remote worker serves as WorkerPolicy(W, name) itself.
func (h *httpConn) rewriteStart(body []byte) ([]byte, error) {
	decoder := json.NewDecoder(bytes.NewReader(body))
	decoder.UseNumber()
	var params map[string]any
	if err := decoder.Decode(&params); err != nil {
		return nil, err
	}
	config, ok := params["config"].(map[string]any)
	if !ok {
		return body, nil
	}
	worker := h.opts.Worker
	if controller, ok := config["controller"].(map[string]any); ok && controller["kind"] == KindHost {
		// What the client serves now: Update may have added or withdrawn controllers since
		// ConnectHTTP.
		name, _ := controller["name"].(string)
		if h.owner.serves(0, name) {
			controller["kind"] = KindWorker
			controller["worker"] = worker
		}
	}
	workers, _ := config["workers"].(map[string]any)
	if workers == nil {
		workers = map[string]any{}
	}
	if _, named := workers[worker]; !named {
		workers[worker] = map[string]any{"kind": "remote"}
	}
	config["workers"] = workers
	return encodeBody(params)
}

// shutdown stops the lease loop, the event streams and the requests in flight.
func (h *httpConn) shutdown() error {
	var err error
	if h.lease != nil {
		err = h.lease.stop(h.opts.ShutdownTimeout)
	}
	if h.owned {
		h.client.CloseIdleConnections()
	}
	return err
}
