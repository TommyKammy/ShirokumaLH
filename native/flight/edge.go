package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"regexp"
	"strconv"
	"strings"
	"time"

	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

const (
	maxEdgeErrorBytes = 1 << 20
	maxEdgeJSONBytes  = 64 << 20
	pageLinkPattern   = `^/v1/query-results/([0-9a-f]{32})/([0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12})/pages/(0|[1-9][0-9]{0,9})$`
)

var (
	pageLinkRE = regexp.MustCompile(pageLinkPattern)
	codeRE     = regexp.MustCompile(`^[A-Za-z][A-Za-z0-9_]{0,95}$`)
	uuidRE     = regexp.MustCompile(`^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$`)
)

// EdgeError is a structured error from the local edge HTTP API.
type EdgeError struct {
	HTTPStatus int
	Code       string
	SQLState   string
	Message    string
	QueryID    string
}

func (e *EdgeError) Error() string {
	var b strings.Builder
	if e.Code != "" {
		b.WriteString(e.Code)
	} else {
		fmt.Fprintf(&b, "EDGE_HTTP_%d", e.HTTPStatus)
	}
	if e.SQLState != "" {
		fmt.Fprintf(&b, " (SQLSTATE %s)", e.SQLState)
	}
	if e.Message != "" {
		fmt.Fprintf(&b, ": %s", e.Message)
	}
	if e.QueryID != "" {
		fmt.Fprintf(&b, " [query_id=%s]", e.QueryID)
	}
	return b.String()
}

func (e *EdgeError) GRPCError() error {
	code := grpcCodeForEdge(e)
	return status.Error(code, e.Error())
}

func grpcCodeForEdge(e *EdgeError) codes.Code {
	switch strings.ToUpper(e.Code) {
	case "INVALID_TOKEN", "UNAUTHENTICATED", "PAT_EXPIRED", "PAT_REVOKED", "TOKEN_EXPIRED", "TOKEN_REVOKED":
		return codes.Unauthenticated
	case "INSUFFICIENT_PRIVILEGES", "ACCESS_DENIED", "POLICY_VIOLATION":
		return codes.PermissionDenied
	case "OBJECT_NOT_FOUND", "ACTIVE_QUERY_NOT_FOUND":
		return codes.NotFound
	case "SYNTAX_ERROR", "INVALID_PARAMETER_VALUE", "INVALID_ARGUMENT", "INVALID_VALUE_FOR_TYPE":
		return codes.InvalidArgument
	case "FEATURE_NOT_SUPPORTED", "NOT_IMPLEMENTED":
		return codes.Unimplemented
	case "QUERY_CANCELLED":
		return codes.Canceled
	case "STATEMENT_TIMEOUT", "QUEUE_TIMEOUT":
		return codes.DeadlineExceeded
	case "RESOURCE_LIMIT_EXCEEDED", "NUMERIC_VALUE_OUT_OF_RANGE":
		return codes.ResourceExhausted
	case "AUTHORIZATION_UNAVAILABLE", "WAREHOUSE_SUSPENDED", "AI_UNAVAILABLE":
		return codes.Unavailable
	case "STALE_TABLE_SELECTION", "CATALOG_VERSION_CHANGED", "OBJECT_ALREADY_EXISTS", "COMMIT_CONFLICT", "OPERATION_ID_CONFLICT":
		return codes.Aborted
	case "OPERATION_OUTCOME_UNKNOWN", "INTERNAL_ERROR":
		return codes.Internal
	case "OPERATION_ID_EXPIRED", "OPERATION_ID_CLOCK_SKEW":
		return codes.InvalidArgument
	}
	switch e.HTTPStatus {
	case http.StatusBadRequest, http.StatusUnprocessableEntity:
		return codes.InvalidArgument
	case http.StatusUnauthorized:
		return codes.Unauthenticated
	case http.StatusForbidden:
		return codes.PermissionDenied
	case http.StatusNotFound:
		return codes.NotFound
	case http.StatusConflict, http.StatusPreconditionFailed:
		return codes.Aborted
	case http.StatusRequestTimeout, http.StatusGatewayTimeout:
		return codes.DeadlineExceeded
	case http.StatusTooManyRequests:
		return codes.ResourceExhausted
	case http.StatusMethodNotAllowed, http.StatusNotImplemented:
		return codes.Unimplemented
	case http.StatusServiceUnavailable, http.StatusBadGateway:
		return codes.Unavailable
	case 499:
		return codes.Canceled
	case http.StatusInternalServerError:
		return codes.Internal
	default:
		if e.HTTPStatus >= 500 {
			return codes.Internal
		}
		if e.HTTPStatus >= 400 {
			return codes.Unknown
		}
		return codes.Internal
	}
}

// JSONColumn is a column in a control-plane JSON SQL result.
type JSONColumn struct {
	Name string `json:"name"`
	Type string `json:"type"`
}

// JSONResult is the edge's JSON response for control-plane statements.
type JSONResult struct {
	Route       string       `json:"route"`
	Version     any          `json:"version"`
	Columns     []JSONColumn `json:"columns"`
	Rows        [][]any      `json:"rows"`
	Warehouse   string       `json:"warehouse"`
	WarehouseID string       `json:"warehouse_id"`
	Operation   any          `json:"operation"`
	Error       string       `json:"error"`
}

// SQLResponse is either a parsed JSON result or an open Arrow IPC stream.
type SQLResponse struct {
	JSON      *JSONResult
	ArrowBody io.ReadCloser
	QueryID   string
	NextPage  string
	FirstPage string
	Route     string
	AuthzVer  string
}

func (r *SQLResponse) Close() {
	if r != nil && r.ArrowBody != nil {
		_ = r.ArrowBody.Close()
		r.ArrowBody = nil
	}
}

// PageResponse is an open Arrow IPC stream for a saved result page.
type PageResponse struct {
	Body     io.ReadCloser
	QueryID  string
	NextPage string
}

func (r *PageResponse) Close() {
	if r != nil && r.Body != nil {
		_ = r.Body.Close()
		r.Body = nil
	}
}

// EdgeClient forwards requests to a fixed local Native edge base URL.
type EdgeClient struct {
	base *url.URL
	http *http.Client
}

func newEdgeClient(raw string) (*EdgeClient, error) {
	base, err := validateEdgeURL(raw)
	if err != nil {
		return nil, err
	}
	return &EdgeClient{
		base: base,
		http: &http.Client{
			Timeout: 0,
			CheckRedirect: func(*http.Request, []*http.Request) error {
				return http.ErrUseLastResponse
			},
		},
	}, nil
}

func (c *EdgeClient) pathURL(path string) *url.URL {
	u := *c.base
	u.Path = path
	u.RawPath = ""
	u.RawQuery = ""
	u.Fragment = ""
	return &u
}

func (c *EdgeClient) newRequest(ctx context.Context, method, path string, body []byte, token string) (*http.Request, error) {
	req, err := http.NewRequestWithContext(ctx, method, c.pathURL(path).String(), nil)
	if err != nil {
		return nil, err
	}
	if body != nil {
		req.Body = io.NopCloser(bytes.NewReader(body))
		req.ContentLength = int64(len(body))
		req.Header.Set("Content-Type", "application/json")
	}
	req.Header.Set("Accept", "application/json, application/vnd.apache.arrow.stream")
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("User-Agent", "shirokuma-flight/1")
	return req, nil
}

func readLimited(r io.Reader, limit int64) ([]byte, error) {
	return io.ReadAll(io.LimitReader(r, limit+1))
}

func structuredEdgeError(statusCode int, body []byte, headerQueryID string) *EdgeError {
	e := &EdgeError{HTTPStatus: statusCode, QueryID: headerQueryID}
	var parsed struct {
		Code     string `json:"code"`
		SQLState string `json:"sqlstate"`
		Message  string `json:"message"`
		QueryID  string `json:"query_id"`
		Error    string `json:"error"`
	}
	if len(body) > 0 && json.Unmarshal(body, &parsed) == nil {
		e.Code = strings.TrimSpace(parsed.Code)
		e.SQLState = strings.TrimSpace(parsed.SQLState)
		e.Message = strings.TrimSpace(parsed.Message)
		if parsed.QueryID != "" {
			e.QueryID = parsed.QueryID
		}
		if e.Code == "" && parsed.Error != "" {
			e.Message = parsed.Error
			if codeRE.MatchString(parsed.Error) {
				e.Code = strings.ToUpper(parsed.Error)
			}
		}
	}
	if e.Message == "" {
		e.Message = fmt.Sprintf("edge returned HTTP %d", statusCode)
	}
	return e
}

func (c *EdgeClient) send(ctx context.Context, method, path string, body []byte, token string) (*http.Response, error) {
	req, err := c.newRequest(ctx, method, path, body, token)
	if err != nil {
		return nil, err
	}
	resp, err := c.http.Do(req)
	if err != nil {
		return nil, err
	}
	return resp, nil
}

func (c *EdgeClient) errorFromResponse(resp *http.Response) error {
	defer resp.Body.Close()
	body, err := readLimited(resp.Body, maxEdgeErrorBytes)
	if err != nil {
		return &EdgeError{HTTPStatus: resp.StatusCode, Message: fmt.Sprintf("edge returned HTTP %d", resp.StatusCode), QueryID: resp.Header.Get("x-shirokuma-query-id")}
	}
	return structuredEdgeError(resp.StatusCode, body, resp.Header.Get("x-shirokuma-query-id"))
}

// VerifyToken checks the PAT against the edge's SQL session endpoint. It is
// called for every incoming Flight RPC and never caches its result.
func (c *EdgeClient) VerifyToken(ctx context.Context, token string) error {
	resp, err := c.send(ctx, http.MethodGet, "/v1/session", nil, token)
	if err != nil {
		return err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return c.errorFromResponse(resp)
	}
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 1<<20))
	_ = resp.Body.Close()
	return nil
}

type ActiveQuery struct {
	QueryID         string `json:"query_id"`
	ClientRequestID string `json:"client_request_id"`
}

type activeQueriesResponse struct {
	Queries []ActiveQuery `json:"queries"`
}

func (c *EdgeClient) ActiveQueries(ctx context.Context, token string) ([]ActiveQuery, error) {
	resp, err := c.send(ctx, http.MethodGet, "/v1/queries/active", nil, token)
	if err != nil {
		return nil, err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, c.errorFromResponse(resp)
	}
	defer resp.Body.Close()
	body, err := readLimited(resp.Body, maxEdgeJSONBytes)
	if err != nil {
		return nil, err
	}
	var parsed activeQueriesResponse
	if err := json.Unmarshal(body, &parsed); err != nil {
		return nil, fmt.Errorf("invalid active queries response: %w", err)
	}
	return parsed.Queries, nil
}

type activeMatch int

const (
	activeNoMatch activeMatch = iota
	activeUniqueMatch
	activeAmbiguousMatch
)

// matchActiveQuery selects only the active query whose client_request_id
// exactly matches the statement's own lower-case UUIDv4. Missing, empty or
// ambiguous matches never select another query.
func matchActiveQuery(queries []ActiveQuery, clientRequestID string) (string, activeMatch) {
	if clientRequestID == "" {
		return "", activeNoMatch
	}
	ids := make(map[string]struct{})
	var matched string
	for _, q := range queries {
		if q.ClientRequestID != clientRequestID || q.QueryID == "" {
			continue
		}
		matched = q.QueryID
		ids[q.QueryID] = struct{}{}
	}
	switch len(ids) {
	case 0:
		return "", activeNoMatch
	case 1:
		return matched, activeUniqueMatch
	default:
		return "", activeAmbiguousMatch
	}
}

func validatePageLink(link string) (string, error) {
	link = strings.TrimSpace(link)
	if link == "" {
		return "", fmt.Errorf("empty page link")
	}
	u, err := url.Parse(link)
	if err != nil {
		return "", fmt.Errorf("invalid page link")
	}
	if u.IsAbs() || u.Host != "" || u.Scheme != "" {
		return "", fmt.Errorf("page link must be relative")
	}
	if !strings.HasPrefix(u.Path, "/") || strings.HasPrefix(u.Path, "//") || u.RawQuery != "" || u.Fragment != "" {
		return "", fmt.Errorf("invalid page link")
	}
	if !pageLinkRE.MatchString(u.Path) {
		return "", fmt.Errorf("invalid page link path")
	}
	return u.Path, nil
}

// SQL executes one SQL statement with pageSize (0 omits page_size) and a
// per-statement lowercase UUIDv4 client_request_id.
func (c *EdgeClient) SQL(ctx context.Context, token, sql string, pageSize int, clientRequestID string) (*SQLResponse, error) {
	if clientRequestID == "" {
		id, err := newLowerUUIDv4()
		if err != nil {
			return nil, err
		}
		clientRequestID = id
	}
	payload := struct {
		SQL             string `json:"sql"`
		PageSize        int    `json:"page_size,omitempty"`
		ClientRequestID string `json:"client_request_id"`
	}{SQL: sql, PageSize: pageSize, ClientRequestID: clientRequestID}
	body, err := json.Marshal(payload)
	if err != nil {
		return nil, err
	}
	resp, err := c.send(ctx, http.MethodPost, "/v1/sql", body, token)
	if err != nil {
		return nil, err
	}
	queryID := resp.Header.Get("x-shirokuma-query-id")
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, c.errorFromResponse(resp)
	}
	contentType := strings.ToLower(strings.TrimSpace(strings.Split(resp.Header.Get("Content-Type"), ";")[0]))
	out := &SQLResponse{
		QueryID:   queryID,
		NextPage:  resp.Header.Get("x-shirokuma-next-page"),
		FirstPage: resp.Header.Get("x-shirokuma-first-page"),
		Route:     resp.Header.Get("x-shirokuma-route"),
		AuthzVer:  resp.Header.Get("x-shirokuma-authz-version"),
	}
	switch {
	case contentType == "application/json":
		defer resp.Body.Close()
		raw, err := readLimited(resp.Body, maxEdgeJSONBytes)
		if err != nil {
			return nil, err
		}
		if int64(len(raw)) > maxEdgeJSONBytes {
			return nil, fmt.Errorf("edge JSON response too large")
		}
		var parsed JSONResult
		dec := json.NewDecoder(bytes.NewReader(raw))
		dec.UseNumber()
		if err := dec.Decode(&parsed); err != nil {
			return nil, fmt.Errorf("invalid edge JSON response: %w", err)
		}
		if parsed.Error != "" && len(parsed.Columns) == 0 {
			return nil, &EdgeError{HTTPStatus: resp.StatusCode, Code: "EDGE_ERROR", Message: parsed.Error, QueryID: queryID}
		}
		out.JSON = &parsed
		return out, nil
	case contentType == "application/vnd.apache.arrow.stream" || strings.Contains(contentType, "arrow"):
		out.ArrowBody = resp.Body
		return out, nil
	default:
		_ = resp.Body.Close()
		return nil, fmt.Errorf("unexpected edge content type %q", contentType)
	}
}

// OpenPage fetches a saved result page from the edge using the current PAT.
func (c *EdgeClient) OpenPage(ctx context.Context, token, link string) (*PageResponse, error) {
	path, err := validatePageLink(link)
	if err != nil {
		return nil, &EdgeError{HTTPStatus: http.StatusBadGateway, Code: "INTERNAL_ERROR", Message: err.Error()}
	}
	resp, err := c.send(ctx, http.MethodGet, path, nil, token)
	if err != nil {
		return nil, err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, c.errorFromResponse(resp)
	}
	return &PageResponse{
		Body:     resp.Body,
		QueryID:  resp.Header.Get("x-shirokuma-query-id"),
		NextPage: resp.Header.Get("x-shirokuma-next-page"),
	}, nil
}

// CancelQuery cancels an active edge query through the documented SQL control
// statement using the same PAT.
func (c *EdgeClient) CancelQuery(ctx context.Context, token, queryID string) error {
	if !uuidRE.MatchString(queryID) {
		return &EdgeError{HTTPStatus: http.StatusBadRequest, Code: "INVALID_PARAMETER_VALUE", Message: "active query id is invalid"}
	}
	sql := fmt.Sprintf("SELECT SYSTEM$CANCEL_QUERY('%s')", strings.ReplaceAll(strings.ToLower(queryID), "'", "''"))
	resp, err := c.SQL(ctx, token, sql, 0, "")
	if err != nil {
		return err
	}
	resp.Close()
	return nil
}

func tokenHash(token string) [32]byte {
	return sha256.Sum256([]byte(token))
}

func mapContextOrEdgeError(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if errors.Is(err, context.Canceled) {
		return status.Error(codes.Canceled, "request canceled")
	}
	if errors.Is(err, context.DeadlineExceeded) {
		return status.Error(codes.DeadlineExceeded, "request deadline exceeded")
	}
	var edgeErr *EdgeError
	if errors.As(err, &edgeErr) {
		return edgeErr.GRPCError()
	}
	if ctx != nil && ctx.Err() != nil {
		if errors.Is(ctx.Err(), context.Canceled) {
			return status.Error(codes.Canceled, "request canceled")
		}
		return status.Error(codes.DeadlineExceeded, "request deadline exceeded")
	}
	return status.Errorf(codes.Unavailable, "edge request failed: %v", err)
}

func parseJSONInt64(v any) (int64, bool) {
	switch x := v.(type) {
	case json.Number:
		n, err := strconv.ParseInt(string(x), 10, 64)
		return n, err == nil
	case string:
		n, err := strconv.ParseInt(x, 10, 64)
		return n, err == nil
	case int64:
		return x, true
	case int:
		return int64(x), true
	case float64:
		if x == float64(int64(x)) {
			return int64(x), true
		}
	}
	return 0, false
}

func newCancelTimeoutContext() (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.Background(), 5*time.Second)
}
