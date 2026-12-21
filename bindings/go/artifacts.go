package reins

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net/http"
	"strconv"
	"unicode/utf8"
)

// Artifacts of a call in flight (protocol sections 7.10, 8.16 and 11.6, revision 1.4): a served
// handler creates artifacts of its run (put_artifact) and reads artifacts of its run or a
// descendant (artifact) while its request is in flight. On the host connection it needs the
// host capability artifacts (CapArtifacts); a worker needs the worker capability artifacts and,
// leased over HTTP, uses the lease steps artifact_read and artifact_put.

// Kinds of artifacts a host or a worker creates (ArtifactPut.Kind). Only the runtime creates
// diff artifacts, from a workspace.
const (
	ArtifactJSON   = "json"
	ArtifactText   = "text"
	ArtifactLog    = "log"
	ArtifactBinary = "binary"
)

// Encodings of artifact content.
const (
	EncodingUTF8   = "utf8"
	EncodingBase64 = "base64"
)

// ArtifactPut is an artifact a host or a worker creates during a call (section 7.10): never a
// diff. Content is encoded as Encoding says: utf8 (empty means utf8) is the text itself, base64
// is RFC 4648 base64 of the bytes; binary requires base64. NewArtifactPut builds one from bytes.
type ArtifactPut struct {
	Kind      string `json:"kind"`
	Content   string `json:"content"`
	Encoding  string `json:"encoding,omitempty"`
	MediaType string `json:"media_type,omitempty"`
}

// NewArtifactPut is the artifact of the kind holding content: json content must be one JSON
// text, text and log content UTF-8; binary content is sent as base64, the others as UTF-8. An
// empty media type means none.
func NewArtifactPut(kind, mediaType string, content []byte) (ArtifactPut, error) {
	put := ArtifactPut{Kind: kind, MediaType: mediaType}
	switch kind {
	case ArtifactBinary:
		put.Encoding = EncodingBase64
		put.Content = base64.StdEncoding.EncodeToString(content)
		return put, nil
	case ArtifactJSON:
		if !json.Valid(content) {
			return ArtifactPut{}, &Error{Code: CodeInvalidMessage, Message: "the content of a json artifact is not one JSON text", Data: map[string]any{"path": "/content"}}
		}
	case ArtifactText, ArtifactLog:
	default:
		return ArtifactPut{}, &Error{Code: CodeInvalidMessage, Message: fmt.Sprintf("an artifact a host or a worker creates is json, text, log or binary, not %q", kind), Data: map[string]any{"path": "/kind"}}
	}
	if !utf8.Valid(content) {
		return ArtifactPut{}, &Error{Code: CodeInvalidMessage, Message: fmt.Sprintf("the content of a %s artifact is not UTF-8", kind), Data: map[string]any{"path": "/content"}}
	}
	put.Content = string(content)
	return put, nil
}

// Bytes are the content, decoded.
func (p ArtifactPut) Bytes() ([]byte, error) {
	if p.Encoding == EncodingBase64 {
		return base64.StdEncoding.DecodeString(p.Content)
	}
	return []byte(p.Content), nil
}

// putArtifactParams are the params of put_artifact (PutArtifactParams): the artifact and the
// invoke in flight it belongs to.
type putArtifactParams struct {
	Invoke string `json:"invoke"`
	ArtifactPut
}

// WorkerArtifactParams are the params of a worker's artifact request (section 7.10): Invoke is
// the id of the invoke or decide request in flight on the connection the read belongs to; Run
// empty means the run of that request; Offset and Limit nil mean 0 and 65536.
type WorkerArtifactParams struct {
	Invoke string `json:"invoke"`
	Ref    string `json:"ref"`
	Run    string `json:"run,omitempty"`
	Offset *int64 `json:"offset,omitempty"`
	Limit  *int   `json:"limit,omitempty"`
}

// leaseArtifactRead is the lease step artifact_read (section 11.6): GET
// <worker path>/leases/<lease>/artifacts/<ref>, with offset, limit and run in the query in that
// order, each only when set. The lease names the request in flight, so params.Invoke is unused.
func leaseArtifactRead(workerPath, lease string, params WorkerArtifactParams) httpRequest {
	request := httpRequest{method: http.MethodGet, path: workerPath + "/leases/" + segment(lease) + "/artifacts/" + segment(params.Ref)}
	if params.Offset != nil {
		request.query = append(request.query, [2]string{"offset", strconv.FormatInt(*params.Offset, 10)})
	}
	if params.Limit != nil {
		request.query = append(request.query, [2]string{"limit", strconv.Itoa(*params.Limit)})
	}
	if params.Run != "" {
		request.query = append(request.query, [2]string{"run", params.Run})
	}
	return request
}

// leaseArtifactPut is the lease step artifact_put (section 11.6): POST
// <worker path>/leases/<lease>/artifacts with the ArtifactPut as the body.
func leaseArtifactPut(workerPath, lease string, put ArtifactPut) (httpRequest, error) {
	body, err := encodeBody(put)
	if err != nil {
		return httpRequest{}, err
	}
	return httpRequest{method: http.MethodPost, path: workerPath + "/leases/" + segment(lease) + "/artifacts", body: body}, nil
}

// CallArtifacts creates and reads artifacts for one request in flight (section 7.10). A served
// tool handler gets it with ArtifactsFrom; it is valid while the handler runs. On the host
// connection Put needs the host capability artifacts; Read is the host operation artifact
// (section 8.11). On a worker connection both need the worker capability artifacts.
type CallArtifacts struct {
	client *Client
	// invoke is the id of the request in flight on the connection.
	invoke string
	// run is the run of the request.
	run string
	// create is false for a decide request, which reads artifacts but creates none.
	create bool
}

type artifactsKey struct{}

// ArtifactsFrom is the artifacts of the request whose handler received ctx, or nil when the
// request has none (the context does not belong to a served tool, model or controller).
func ArtifactsFrom(ctx context.Context) *CallArtifacts {
	artifacts, _ := ctx.Value(artifactsKey{}).(*CallArtifacts)
	return artifacts
}

// withArtifacts gives a handler's context its artifacts.
func withArtifacts(ctx context.Context, artifacts *CallArtifacts) context.Context {
	return context.WithValue(ctx, artifactsKey{}, artifacts)
}

// Put creates an artifact of the request's run (put_artifact) and answers its descriptor. kind
// is ArtifactJSON, ArtifactText, ArtifactLog or ArtifactBinary (see NewArtifactPut).
func (a *CallArtifacts) Put(ctx context.Context, kind, mediaType string, content []byte) (ArtifactRef, error) {
	put, err := NewArtifactPut(kind, mediaType, content)
	if err != nil {
		return ArtifactRef{}, err
	}
	return a.PutArtifact(ctx, put)
}

// PutArtifact creates the artifact as it is given.
func (a *CallArtifacts) PutArtifact(ctx context.Context, put ArtifactPut) (ArtifactRef, error) {
	if !a.create {
		return ArtifactRef{}, &Error{Code: CodeConflict, Message: "a decide request reads artifacts but creates none", Data: map[string]any{"reason": "not_in_flight"}}
	}
	var ref ArtifactRef
	err := a.client.do(ctx, "put_artifact", putArtifactParams{Invoke: a.invoke, ArtifactPut: put}, &ref, nil)
	return ref, err
}

// Read reads part of an artifact of the request's run, or of the run when it is a descendant
// (an empty run means the request's). Offset and Limit options bound the part as for
// Client.Artifact.
func (a *CallArtifacts) Read(ctx context.Context, run, ref string, options ...CallOption) (ArtifactChunk, error) {
	collected := collect(options)
	var chunk ArtifactChunk
	if a.client.worker == nil {
		// The host reads with the host operation artifact (section 8.11).
		if run == "" {
			run = a.run
		}
		params := map[string]any{"run": run, "ref": ref}
		if collected.offsetSet {
			params["offset"] = collected.offset
		}
		if collected.limitSet {
			params["limit"] = collected.limit
		}
		err := a.client.do(ctx, "artifact", params, &chunk, nil)
		return chunk, err
	}
	params := WorkerArtifactParams{Invoke: a.invoke, Ref: ref, Run: run}
	if collected.offsetSet {
		offset := collected.offset
		params.Offset = &offset
	}
	if collected.limitSet {
		limit := collected.limit
		params.Limit = &limit
	}
	err := a.client.do(ctx, "artifact", params, &chunk, nil)
	return chunk, err
}
