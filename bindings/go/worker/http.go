package worker

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/workerlink"
)

// Bounds of HTTPOptions.
const (
	// DefaultLeases bounds the leased requests handled at once when HTTPOptions.Leases is zero.
	DefaultLeases = 16
	// MaxLeases is the largest HTTPOptions.Leases.
	MaxLeases = 1024
	// MaxTokenFile is the largest token file ServeHTTP reads, in bytes.
	MaxTokenFile = 4096
)

// HTTPOptions serve the handlers of Options as a remote worker (protocol section 11.6).
type HTTPOptions struct {
	Options
	// URL is the runtime's HTTP endpoint; empty means $REINS_URL.
	URL string
	// Token authenticates the worker; empty means the file TokenFile names, then the file
	// $REINS_TOKEN_FILE names, then $REINS_TOKEN.
	Token     string
	TokenFile string
	// Worker is the remote worker's name, which the token's principal must be allowed to
	// serve; empty means $REINS_WORKER.
	Worker string
	// Leases bounds the leased requests handled at once: zero means DefaultLeases; it must not
	// be negative or above MaxLeases.
	Leases int
	// RequestTimeout bounds a request beyond the wait it asks for; zero means 2 minutes.
	RequestTimeout time.Duration
	// HTTPClient sends the requests; nil means the binding's own (TLS from the system roots).
	HTTPClient *http.Client
	// Ready is called once, after the runtime accepted the announcement.
	Ready func()
}

// stopSignals end ServeHTTP. On Windows the Go runtime delivers the console's Ctrl-C and
// Ctrl-Break events as os.Interrupt and its close, logoff and shutdown events as
// syscall.SIGTERM, so this one list covers every platform without a platform branch.
var stopSignals = []os.Signal{os.Interrupt, syscall.SIGTERM}

// ServeHTTP announces the handlers as the remote worker and serves leased requests until ctx
// ends or the process gets SIGINT or SIGTERM (os.Interrupt and syscall.SIGTERM; on Windows,
// Ctrl-C, Ctrl-Break and the close, logoff and shutdown events arrive as these two). Then the
// leases are cancelled and the handlers get Options.Grace. It returns nil, ErrHandlersRunning
// when a handler did not return within the grace period, or why the worker could not start (an
// announcement the runtime refused, a token that cannot be read). The token is never in an
// error or a diagnostic. The variable REINS_TOKEN is removed from the environment first,
// whether or not the token came from it, so that the processes the handlers start do not
// inherit it.
//
// The worker lists the worker capability durable_leases: when a renewal, a delta or the reply
// of a lease fails with a transport error (the runtime restarting), it keeps the work and
// tries again with a growing delay until the lease would have expired, so that a lease of a
// call of a tool that is not idempotent survives a restart of the runtime.
func ServeHTTP(ctx context.Context, opts HTTPOptions) error {
	fromEnvironment := os.Getenv(TokenEnv)
	_ = os.Unsetenv(TokenEnv)
	settled, err := opts.Options.settled()
	if err != nil {
		return err
	}
	switch {
	case opts.Leases == 0:
		opts.Leases = DefaultLeases
	case opts.Leases < 0 || opts.Leases > MaxLeases:
		return fmt.Errorf("worker: %d leases is outside 1 to %d", opts.Leases, MaxLeases)
	}
	url := opts.URL
	if url == "" {
		url = os.Getenv(URLEnv)
	}
	if url == "" {
		return fmt.Errorf("worker: ServeHTTP needs the endpoint: HTTPOptions.URL or $%s", URLEnv)
	}
	name := opts.Worker
	if name == "" {
		name = os.Getenv(WorkerEnv)
	}
	if name == "" {
		return fmt.Errorf("worker: ServeHTTP needs the remote worker's name: HTTPOptions.Worker or $%s", WorkerEnv)
	}
	token, err := resolveToken(opts.Token, opts.TokenFile, fromEnvironment)
	if err != nil {
		return err
	}
	stopping, stop := signal.NotifyContext(ctx, stopSignals...)
	defer stop()
	client, err := reins.ConnectHTTP(stopping, url, token, reins.HTTPOptions{
		Host:         reins.PeerInfo{Name: settled.Name, Version: settled.Version},
		Capabilities: settled.Capabilities,
		Controllers:  settled.Controllers, Tools: settled.Tools, Models: settled.Models, Policies: settled.Policies,
		ContextBuilders: settled.ContextBuilders, Observers: settled.Observers,
		Worker: name, Leases: opts.Leases, RequestTimeout: opts.RequestTimeout, HTTPClient: opts.HTTPClient,
		ShutdownTimeout: settled.Grace, Logf: settled.Logf,
	})
	if err != nil {
		return err
	}
	if opts.Ready != nil {
		opts.Ready()
	}
	<-stopping.Done()
	if err := client.Close(); err != nil {
		settled.Logf("the remote worker stopped: %v", err)
	}
	if workerlink.HandlersRunning(client) {
		return ErrHandlersRunning
	}
	return nil
}

// resolveToken is the token: token, else the content of tokenFile or of the file
// $REINS_TOKEN_FILE names, else fromEnvironment ($REINS_TOKEN). An error names the file, never
// what it holds.
func resolveToken(token, tokenFile, fromEnvironment string) (string, error) {
	if token != "" {
		return token, nil
	}
	path := tokenFile
	if path == "" {
		path = os.Getenv(TokenFileEnv)
	}
	if path != "" {
		return readTokenFile(path)
	}
	if fromEnvironment != "" {
		return fromEnvironment, nil
	}
	return "", fmt.Errorf("worker: ServeHTTP needs a token: HTTPOptions.Token, HTTPOptions.TokenFile, $%s or $%s", TokenFileEnv, TokenEnv)
}

// readTokenFile reads a token file of at most MaxTokenFile bytes, without the white space
// around the token.
func readTokenFile(path string) (string, error) {
	file, err := os.Open(path)
	if err != nil {
		return "", fmt.Errorf("worker: the token file %s cannot be read: %w", path, errorWithoutContent(err))
	}
	defer file.Close()
	if info, err := file.Stat(); err == nil && info.IsDir() {
		return "", fmt.Errorf("worker: the token file %s is a directory", path)
	}
	data, err := io.ReadAll(io.LimitReader(file, MaxTokenFile+1))
	if err != nil {
		return "", fmt.Errorf("worker: the token file %s cannot be read: %w", path, errorWithoutContent(err))
	}
	if len(data) > MaxTokenFile {
		return "", fmt.Errorf("worker: the token file %s is longer than %d bytes", path, MaxTokenFile)
	}
	token := string(bytes.TrimSpace(data))
	if token == "" {
		return "", fmt.Errorf("worker: the token file %s is empty", path)
	}
	return token, nil
}

// errorWithoutContent is the cause of a failed file operation: the operating system's error
// (a path error already names the file).
func errorWithoutContent(err error) error {
	var pathError *os.PathError
	if errors.As(err, &pathError) {
		return pathError.Err
	}
	return err
}
