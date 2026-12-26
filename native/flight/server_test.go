package main

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/apache/arrow-go/v18/arrow"
	"github.com/apache/arrow-go/v18/arrow/array"
	"github.com/apache/arrow-go/v18/arrow/flight"
	"github.com/apache/arrow-go/v18/arrow/flight/flightsql"
	"github.com/apache/arrow-go/v18/arrow/ipc"
	"github.com/apache/arrow-go/v18/arrow/memory"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
)

type recordedSQL struct {
	SQL             string
	PageSize        int
	ClientRequestID string
	Token           string
}

type recordedAudit struct {
	SQL     string
	Status  string
	QueryID string
}

type activeQueryRecord struct {
	ClientRequestID string
	Cancel          chan struct{}
}

type mockEdge struct {
	t     *testing.T
	URL   string
	http  *httptest.Server
	mu    sync.Mutex
	valid map[string]bool

	sessionCalls int
	sqlCalls     []recordedSQL
	pageCalls    []string
	audits       []recordedAudit

	sqlFn               func(w http.ResponseWriter, r *http.Request, token, sql string, pageSize int)
	pageFn              func(w http.ResponseWriter, r *http.Request, token, path string)
	hideClientRequestID bool

	active map[string]activeQueryRecord
}

func newMockEdge(t *testing.T) *mockEdge {
	t.Helper()
	m := &mockEdge{t: t, valid: make(map[string]bool), active: make(map[string]activeQueryRecord)}
	m.http = httptest.NewServer(m)
	m.URL = m.http.URL
	t.Cleanup(m.http.Close)
	// Cleanup order is LIFO: release blocked synthetic handlers before
	// httptest.Server.Close waits for their connections.
	t.Cleanup(m.releaseAllActive)
	return m
}

func (m *mockEdge) setToken(token string, valid bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if valid {
		m.valid[token] = true
	} else {
		delete(m.valid, token)
	}
}

func (m *mockEdge) bearerToken(r *http.Request) string {
	h := r.Header.Get("Authorization")
	if !strings.HasPrefix(h, "Bearer ") {
		return ""
	}
	return strings.TrimPrefix(h, "Bearer ")
}

func (m *mockEdge) authorize(w http.ResponseWriter, r *http.Request) (string, bool) {
	token := m.bearerToken(r)
	m.mu.Lock()
	ok := m.valid[token]
	m.mu.Unlock()
	if !ok {
		m.writeError(w, http.StatusUnauthorized, "INVALID_TOKEN", "28000", "The token is invalid.", "")
		return "", false
	}
	return token, true
}

func (m *mockEdge) writeJSON(w http.ResponseWriter, status int, v any, headers map[string]string) {
	m.t.Helper()
	data, err := json.Marshal(v)
	if err != nil {
		m.t.Fatal(err)
	}
	w.Header().Set("Content-Type", "application/json")
	for k, v := range headers {
		w.Header().Set(k, v)
	}
	w.WriteHeader(status)
	_, _ = w.Write(data)
}

func (m *mockEdge) writeError(w http.ResponseWriter, status int, code, sqlstate, message, queryID string) {
	h := map[string]string{}
	if queryID != "" {
		h["x-shirokuma-query-id"] = queryID
	}
	m.writeJSON(w, status, map[string]string{
		"code": code, "sqlstate": sqlstate, "message": message,
	}, h)
}

func (m *mockEdge) recordAudit(sql, status, queryID string) {
	m.mu.Lock()
	m.audits = append(m.audits, recordedAudit{SQL: sql, Status: status, QueryID: queryID})
	m.mu.Unlock()
}

func (m *mockEdge) lastSQLCall() recordedSQL {
	m.mu.Lock()
	defer m.mu.Unlock()
	if len(m.sqlCalls) == 0 {
		return recordedSQL{}
	}
	return m.sqlCalls[len(m.sqlCalls)-1]
}

func (m *mockEdge) releaseActive(id string) {
	m.mu.Lock()
	entry, ok := m.active[id]
	if ok {
		delete(m.active, id)
	}
	m.mu.Unlock()
	if ok && entry.Cancel != nil {
		close(entry.Cancel)
	}
}

func (m *mockEdge) releaseAllActive() {
	m.mu.Lock()
	entries := make([]activeQueryRecord, 0, len(m.active))
	for id, entry := range m.active {
		delete(m.active, id)
		entries = append(entries, entry)
	}
	m.mu.Unlock()
	for _, entry := range entries {
		if entry.Cancel != nil {
			close(entry.Cancel)
		}
	}
}

func (m *mockEdge) activeIDs() []string {
	m.mu.Lock()
	defer m.mu.Unlock()
	ids := make([]string, 0, len(m.active))
	for id := range m.active {
		ids = append(ids, id)
	}
	return ids
}

func (m *mockEdge) counts() (sessionCalls, sqlCalls, pageCalls int) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.sessionCalls, len(m.sqlCalls), len(m.pageCalls)
}

func (m *mockEdge) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	switch {
	case r.URL.Path == "/v1/session" && r.Method == http.MethodGet:
		m.mu.Lock()
		m.sessionCalls++
		m.mu.Unlock()
		if _, ok := m.authorize(w, r); !ok {
			return
		}
		m.writeJSON(w, http.StatusOK, map[string]any{"user": "TEST", "role": "ACCOUNTADMIN"}, nil)
	case r.URL.Path == "/v1/queries/active" && r.Method == http.MethodGet:
		if _, ok := m.authorize(w, r); !ok {
			return
		}
		ids := m.activeIDs()
		queries := make([]map[string]string, 0, len(ids))
		m.mu.Lock()
		hideClientRequestID := m.hideClientRequestID
		for _, id := range ids {
			entry := m.active[id]
			row := map[string]string{"query_id": id, "query_tag": "", "warehouse_id": strings.Repeat("a", 32)}
			if !hideClientRequestID && entry.ClientRequestID != "" {
				row["client_request_id"] = entry.ClientRequestID
			}
			queries = append(queries, row)
		}
		m.mu.Unlock()
		m.writeJSON(w, http.StatusOK, map[string]any{"queries": queries}, nil)
	case r.URL.Path == "/v1/sql" && r.Method == http.MethodPost:
		token, ok := m.authorize(w, r)
		if !ok {
			return
		}
		defer r.Body.Close()
		raw, _ := io.ReadAll(r.Body)
		var body struct {
			SQL             string `json:"sql"`
			PageSize        int    `json:"page_size"`
			ClientRequestID string `json:"client_request_id"`
		}
		if err := json.Unmarshal(raw, &body); err != nil {
			m.writeError(w, http.StatusBadRequest, "INVALID_PARAMETER_VALUE", "22023", "invalid JSON body", "")
			return
		}
		m.mu.Lock()
		m.sqlCalls = append(m.sqlCalls, recordedSQL{
			SQL: body.SQL, PageSize: body.PageSize,
			ClientRequestID: body.ClientRequestID, Token: token,
		})
		fn := m.sqlFn
		m.mu.Unlock()
		if fn == nil {
			m.writeError(w, http.StatusBadRequest, "SYNTAX_ERROR", "42000", "no SQL handler", "")
			return
		}
		fn(w, r, token, body.SQL, body.PageSize)
	case strings.HasPrefix(r.URL.Path, "/v1/query-results/") && r.Method == http.MethodGet:
		token, ok := m.authorize(w, r)
		if !ok {
			return
		}
		m.mu.Lock()
		m.pageCalls = append(m.pageCalls, r.URL.Path)
		fn := m.pageFn
		m.mu.Unlock()
		if fn == nil {
			m.writeError(w, http.StatusNotFound, "OBJECT_NOT_FOUND", "42S02", "Page not found.", "")
			return
		}
		fn(w, r, token, r.URL.Path)
	default:
		m.writeError(w, http.StatusNotFound, "OBJECT_NOT_FOUND", "42S02", "Not found.", "")
	}
}

func newTestServer(t *testing.T, edgeURL string, opts Options) string {
	t.Helper()
	client, err := newEdgeClient(edgeURL)
	if err != nil {
		t.Fatal(err)
	}
	srv, err := NewServerWithClient(client, opts)
	if err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	gs := srv.GRPCServer()
	serveDone := make(chan struct{})
	go func() {
		defer close(serveDone)
		_ = gs.Serve(ln)
	}()
	t.Cleanup(func() {
		gs.Stop()
		_ = ln.Close()
		srv.Close()
		<-serveDone
	})
	return ln.Addr().String()
}

func newTestClient(t *testing.T, addr string) *flightsql.Client {
	t.Helper()
	c, err := flightsql.NewClient(addr, nil, nil, grpc.WithTransportCredentials(insecure.NewCredentials()))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = c.Close() })
	return c
}

func authContext(token string) context.Context {
	return metadata.AppendToOutgoingContext(context.Background(), "authorization", "Bearer "+token)
}

func ipcStream(t *testing.T, schema *arrow.Schema, values []int64) []byte {
	t.Helper()
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema)
	defer bldr.Release()
	ib := bldr.Field(0).(*array.Int64Builder)
	for _, v := range values {
		ib.Append(v)
	}
	batch := bldr.NewRecordBatch()
	defer batch.Release()
	var buf bytes.Buffer
	w := ipc.NewWriter(&buf, ipc.WithSchema(schema))
	if err := w.Write(batch); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

func writeArrow(w http.ResponseWriter, data []byte, headers map[string]string) {
	w.Header().Set("Content-Type", "application/vnd.apache.arrow.stream")
	for k, v := range headers {
		w.Header().Set(k, v)
	}
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(data)
}

func readInt64Column(t *testing.T, fc *flightsql.Client, ctx context.Context, ticket *flight.Ticket) (*arrow.Schema, []int64) {
	t.Helper()
	rdr, err := fc.DoGet(ctx, ticket)
	if err != nil {
		t.Fatal(err)
	}
	defer rdr.Release()
	schema := rdr.Schema()
	var out []int64
	for rdr.Next() {
		rec := rdr.RecordBatch()
		col := rec.Column(0).(*array.Int64)
		for i := 0; i < col.Len(); i++ {
			out = append(out, col.Value(i))
		}
	}
	if err := rdr.Err(); err != nil {
		t.Fatal(err)
	}
	return schema, out
}

func TestServerRequiresBearerPATOnEveryRPC(t *testing.T) {
	edge := newMockEdge(t)
	edge.setToken("pat-valid", true)
	addr := newTestServer(t, edge.URL, Options{PageSize: 10})
	fc := newTestClient(t, addr)

	// Missing and malformed metadata fail before contacting the edge.
	if _, err := fc.Execute(context.Background(), "SELECT 1"); status.Code(err) != codes.Unauthenticated {
		t.Fatalf("missing token: got %v", err)
	}
	malformed := metadata.AppendToOutgoingContext(context.Background(), "authorization", "Token pat-valid")
	if _, err := fc.Execute(malformed, "SELECT 1"); status.Code(err) != codes.Unauthenticated {
		t.Fatalf("malformed token: got %v", err)
	}
	sessionCalls, sqlCalls, _ := edge.counts()
	if sessionCalls != 0 || sqlCalls != 0 {
		t.Fatalf("unauthenticated requests reached edge: session=%d sql=%d", sessionCalls, sqlCalls)
	}

	// Unknown tokens are checked against the edge and rejected there.
	if _, err := fc.Execute(authContext("pat-unknown"), "SELECT 1"); status.Code(err) != codes.Unauthenticated {
		t.Fatalf("unknown token: got %v", err)
	}
	sessionCalls, sqlCalls, _ = edge.counts()
	if sessionCalls != 1 || sqlCalls != 0 {
		t.Fatalf("expected one session check and no SQL: session=%d sql=%d", sessionCalls, sqlCalls)
	}

	// Metadata GetSchema calls are also authenticated, including wrapper methods.
	if _, err := fc.GetCatalogsSchema(authContext("pat-valid")); err != nil {
		t.Fatalf("catalogs schema with valid token: %v", err)
	}
	sessionCalls, _, _ = edge.counts()
	if sessionCalls != 2 {
		t.Fatalf("expected session check on GetSchema, got %d", sessionCalls)
	}
	if _, err := fc.GetCatalogsSchema(authContext("pat-unknown")); status.Code(err) != codes.Unauthenticated {
		t.Fatalf("revoked GetSchema: got %v", err)
	}
	sessionCalls, _, _ = edge.counts()
	if sessionCalls != 3 {
		t.Fatalf("expected fresh session check, got %d", sessionCalls)
	}
}

func TestQueryExecutionRevocationAndTicketBinding(t *testing.T) {
	edge := newMockEdge(t)
	edge.setToken("pat-a", true)
	edge.setToken("pat-b", true)
	schema := arrow.NewSchema([]arrow.Field{{Name: "X", Type: arrow.PrimitiveTypes.Int64}}, nil)
	queryID := "11111111-1111-4111-8111-111111111111"
	edge.sqlFn = func(w http.ResponseWriter, _ *http.Request, _ string, sql string, pageSize int) {
		if sql != "SELECT X" {
			edge.writeError(w, http.StatusNotFound, "OBJECT_NOT_FOUND", "42S02", "unknown SQL", "")
			return
		}
		if pageSize != 7 {
			edge.writeError(w, http.StatusBadRequest, "INVALID_PARAMETER_VALUE", "22023", fmt.Sprintf("unexpected page_size %d", pageSize), "")
			return
		}
		edge.recordAudit(sql, "SUCCESS", queryID)
		writeArrow(w, ipcStream(t, schema, []int64{3, 4}), map[string]string{
			"x-shirokuma-query-id": queryID,
			"x-shirokuma-route":    "warehouse",
		})
	}
	addr := newTestServer(t, edge.URL, Options{PageSize: 7})
	fc := newTestClient(t, addr)
	ctxA := authContext("pat-a")

	info, err := fc.Execute(ctxA, "SELECT X")
	if err != nil {
		t.Fatal(err)
	}
	sessionCalls, sqlCalls, _ := edge.counts()
	if sessionCalls != 1 || sqlCalls != 0 {
		t.Fatalf("GetFlightInfo should not execute SQL: session=%d sql=%d", sessionCalls, sqlCalls)
	}

	// Revocation between GetFlightInfo and DoGet rejects saved result acquisition.
	edge.setToken("pat-a", false)
	if _, err := fc.DoGet(ctxA, info.Endpoint[0].Ticket); status.Code(err) != codes.Unauthenticated {
		t.Fatalf("revoked DoGet: got %v", err)
	}
	sessionCalls, sqlCalls, _ = edge.counts()
	if sessionCalls != 2 || sqlCalls != 0 {
		t.Fatalf("revoked DoGet reached SQL: session=%d sql=%d", sessionCalls, sqlCalls)
	}

	// A ticket is bound to the PAT that created it.
	edge.setToken("pat-a", true)
	if _, err := fc.DoGet(authContext("pat-b"), info.Endpoint[0].Ticket); status.Code(err) != codes.NotFound {
		t.Fatalf("ticket with other PAT: got %v", err)
	}
	sessionCalls, sqlCalls, _ = edge.counts()
	if sessionCalls != 3 || sqlCalls != 0 {
		t.Fatalf("wrong PAT ticket reached SQL: session=%d sql=%d", sessionCalls, sqlCalls)
	}

	// The original PAT can execute the statement once.
	gotSchema, rows := readInt64Column(t, fc, ctxA, info.Endpoint[0].Ticket)
	if gotSchema.Field(0).Name != "X" || len(rows) != 2 || rows[0] != 3 || rows[1] != 4 {
		t.Fatalf("unexpected result: schema=%v rows=%v", gotSchema, rows)
	}
	edge.mu.Lock()
	if len(edge.sqlCalls) != 1 || edge.sqlCalls[0].SQL != "SELECT X" || edge.sqlCalls[0].PageSize != 7 || edge.sqlCalls[0].Token != "pat-a" {
		t.Fatalf("unexpected SQL call: %+v", edge.sqlCalls)
	}
	if !lowerUUIDv4RE.MatchString(edge.sqlCalls[0].ClientRequestID) {
		t.Fatalf("invalid client_request_id: %q", edge.sqlCalls[0].ClientRequestID)
	}
	if len(edge.audits) != 1 || edge.audits[0].Status != "SUCCESS" || edge.audits[0].QueryID != queryID {
		t.Fatalf("unexpected audit: %+v", edge.audits)
	}
	edge.mu.Unlock()

	// Single-use statement ticket cannot be fetched twice.
	if _, err := fc.DoGet(ctxA, info.Endpoint[0].Ticket); status.Code(err) != codes.NotFound {
		t.Fatalf("second DoGet: got %v", err)
	}
}

func TestJSONControlResultThroughFlight(t *testing.T) {
	edge := newMockEdge(t)
	edge.setToken("pat-json", true)
	edge.sqlFn = func(w http.ResponseWriter, _ *http.Request, _ string, sql string, _ int) {
		if sql != "SHOW DATABASES" {
			edge.writeError(w, http.StatusBadRequest, "SYNTAX_ERROR", "42000", "unexpected SQL", "")
			return
		}
		edge.recordAudit(sql, "SUCCESS", "22222222-2222-4222-8222-222222222222")
		edge.writeJSON(w, http.StatusOK, map[string]any{
			"route": "control",
			"columns": []map[string]string{
				{"name": "created_on", "type": "timestamp"},
				{"name": "name", "type": "text"},
				{"name": "retention_time", "type": "int"},
			},
			"rows": [][]any{
				{1700000000000000, "SALES", 1},
				{nil, "SECRET", nil},
			},
		}, map[string]string{"x-shirokuma-query-id": "22222222-2222-4222-8222-222222222222"})
	}
	addr := newTestServer(t, edge.URL, Options{PageSize: 9})
	fc := newTestClient(t, addr)
	ctx := authContext("pat-json")
	info, err := fc.Execute(ctx, "SHOW DATABASES")
	if err != nil {
		t.Fatal(err)
	}
	rdr, err := fc.DoGet(ctx, info.Endpoint[0].Ticket)
	if err != nil {
		t.Fatal(err)
	}
	defer rdr.Release()
	if rdr.Schema().Field(0).Type.String() != "timestamp[us, tz=UTC]" {
		t.Fatalf("unexpected timestamp type: %v", rdr.Schema().Field(0).Type)
	}
	var rows int64
	var secondName string
	for rdr.Next() {
		rec := rdr.RecordBatch()
		rows += rec.NumRows()
		names := rec.Column(1).(*array.String)
		secondName = names.Value(0)
		ts := rec.Column(0).(*array.Timestamp)
		if ts.Value(0) != 1700000000000000 || ts.IsValid(1) {
			t.Fatalf("unexpected timestamp values")
		}
	}
	if err := rdr.Err(); err != nil {
		t.Fatal(err)
	}
	if rows != 2 || secondName != "SALES" {
		t.Fatalf("unexpected JSON conversion rows=%d second=%q", rows, secondName)
	}
	edge.mu.Lock()
	if len(edge.sqlCalls) != 1 || edge.sqlCalls[0].PageSize != 9 {
		t.Fatalf("statement SQL should use configured page_size: %+v", edge.sqlCalls)
	}
	edge.mu.Unlock()
}

func TestMetadataGetCatalogsThroughFlight(t *testing.T) {
	edge := newMockEdge(t)
	edge.setToken("pat-meta", true)
	edge.sqlFn = func(w http.ResponseWriter, _ *http.Request, _ string, sql string, pageSize int) {
		if sql != "SHOW DATABASES" || pageSize != 0 {
			edge.writeError(w, http.StatusBadRequest, "SYNTAX_ERROR", "42000", "unexpected metadata SQL", "")
			return
		}
		edge.writeJSON(w, http.StatusOK, map[string]any{
			"route":   "control",
			"columns": []map[string]string{{"name": "name", "type": "text"}},
			"rows":    [][]any{{"SALES"}, {"SECRET"}},
		}, nil)
	}
	addr := newTestServer(t, edge.URL, Options{PageSize: 5})
	fc := newTestClient(t, addr)
	ctx := authContext("pat-meta")
	info, err := fc.GetCatalogs(ctx)
	if err != nil {
		t.Fatal(err)
	}
	rdr, err := fc.DoGet(ctx, info.Endpoint[0].Ticket)
	if err != nil {
		t.Fatal(err)
	}
	defer rdr.Release()
	if rdr.Schema().Field(0).Name != "catalog_name" || rdr.Schema().Field(0).Type.ID() != arrow.STRING {
		t.Fatalf("unexpected catalogs schema: %v", rdr.Schema())
	}
	var names []string
	for rdr.Next() {
		col := rdr.RecordBatch().Column(0).(*array.String)
		for i := 0; i < col.Len(); i++ {
			names = append(names, col.Value(i))
		}
	}
	if err := rdr.Err(); err != nil {
		t.Fatal(err)
	}
	if len(names) != 2 || names[0] != "SALES" || names[1] != "SECRET" {
		t.Fatalf("unexpected catalogs: %v", names)
	}
}

func TestCancelActionCancelsEdgeQueryAndMapsError(t *testing.T) {
	edge := newMockEdge(t)
	edge.setToken("pat-cancel", true)
	slowID := "33333333-3333-4333-8333-333333333333"
	t.Cleanup(func() { edge.releaseActive(slowID) })
	cancelSQL := fmt.Sprintf("SELECT SYSTEM$CANCEL_QUERY('%s')", slowID)
	edge.sqlFn = func(w http.ResponseWriter, r *http.Request, _ string, sql string, _ int) {
		if strings.HasPrefix(sql, "SELECT SYSTEM$CANCEL_QUERY(") {
			if sql != cancelSQL {
				edge.writeError(w, http.StatusBadRequest, "INVALID_PARAMETER_VALUE", "22023", "bad cancel SQL", "")
				return
			}
			edge.mu.Lock()
			active, ok := edge.active[slowID]
			if ok {
				delete(edge.active, slowID)
			}
			edge.mu.Unlock()
			if !ok {
				edge.writeError(w, http.StatusNotFound, "OBJECT_NOT_FOUND", "42S02", "Active query not found.", "")
				return
			}
			close(active.Cancel)
			edge.recordAudit(sql, "SUCCESS", slowID)
			edge.writeJSON(w, http.StatusOK, map[string]any{
				"route":   "control",
				"columns": []map[string]string{{"name": "SYSTEM$CANCEL_QUERY", "type": "text"}},
				"rows":    [][]any{{slowID}},
			}, nil)
			return
		}
		if sql != "SELECT SLOW" {
			edge.writeError(w, http.StatusBadRequest, "SYNTAX_ERROR", "42000", "unexpected SQL", "")
			return
		}
		call := edge.lastSQLCall()
		ch := make(chan struct{})
		edge.mu.Lock()
		edge.active[slowID] = activeQueryRecord{ClientRequestID: call.ClientRequestID, Cancel: ch}
		edge.mu.Unlock()
		select {
		case <-ch:
			edge.recordAudit(sql, "CANCELLED", slowID)
			edge.writeError(w, http.StatusOK+299, "QUERY_CANCELLED", "57014", "The statement was cancelled.", slowID)
		case <-r.Context().Done():
			return
		case <-time.After(5 * time.Second):
			edge.writeError(w, http.StatusGatewayTimeout, "STATEMENT_TIMEOUT", "57014", "timeout", slowID)
		}
	}
	addr := newTestServer(t, edge.URL, Options{PageSize: 10})
	fc := newTestClient(t, addr)
	ctx := authContext("pat-cancel")
	info, err := fc.Execute(ctx, "SELECT SLOW")
	if err != nil {
		t.Fatal(err)
	}
	doGetErr := make(chan error, 1)
	go func() {
		rdr, err := fc.DoGet(ctx, info.Endpoint[0].Ticket)
		if err == nil {
			for rdr.Next() {
			}
			err = rdr.Err()
			rdr.Release()
		}
		doGetErr <- err
	}()
	deadline := time.Now().Add(2 * time.Second)
	for len(edge.activeIDs()) == 0 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	if len(edge.activeIDs()) == 0 {
		t.Fatal("slow query did not start on edge")
	}
	res, err := fc.CancelFlightInfo(ctx, &flight.CancelFlightInfoRequest{Info: info})
	if err != nil {
		t.Fatal(err)
	}
	if res.Status != flight.CancelStatusCancelled && res.Status != flight.CancelStatusCancelling {
		t.Fatalf("unexpected cancel status: %v", res.Status)
	}
	select {
	case err := <-doGetErr:
		if status.Code(err) != codes.Canceled || !strings.Contains(err.Error(), "QUERY_CANCELLED") {
			t.Fatalf("unexpected DoGet error: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("DoGet did not finish after cancel")
	}
	edge.mu.Lock()
	defer edge.mu.Unlock()
	foundCanceled := false
	foundCancelSQL := false
	for _, a := range edge.audits {
		if a.SQL == "SELECT SLOW" && a.Status == "CANCELLED" && a.QueryID == slowID {
			foundCanceled = true
		}
		if a.SQL == cancelSQL && a.Status == "SUCCESS" {
			foundCancelSQL = true
		}
	}
	if !foundCanceled || !foundCancelSQL {
		t.Fatalf("missing audit entries: %+v", edge.audits)
	}
	if len(edge.sqlCalls) < 1 || !lowerUUIDv4RE.MatchString(edge.sqlCalls[0].ClientRequestID) {
		t.Fatalf("slow query missing valid client_request_id: %+v", edge.sqlCalls)
	}
}

func TestCancelRefusesWithoutUniqueClientRequestIDMatch(t *testing.T) {
	edge := newMockEdge(t)
	edge.setToken("pat-nocancel", true)
	edge.mu.Lock()
	edge.hideClientRequestID = true
	edge.mu.Unlock()
	slowID := "77777777-7777-4777-8777-777777777777"
	slowStarted := make(chan struct{}, 1)
	var cancelSQLSeen atomic.Bool
	edge.sqlFn = func(w http.ResponseWriter, r *http.Request, _ string, sql string, _ int) {
		if strings.HasPrefix(sql, "SELECT SYSTEM$CANCEL_QUERY(") {
			cancelSQLSeen.Store(true)
			edge.writeError(w, http.StatusNotFound, "OBJECT_NOT_FOUND", "42S02", "Active query not found.", "")
			return
		}
		if sql != "SELECT SLOW" {
			edge.writeError(w, http.StatusBadRequest, "SYNTAX_ERROR", "42000", "unexpected SQL", "")
			return
		}
		call := edge.lastSQLCall()
		ch := make(chan struct{})
		edge.mu.Lock()
		edge.active[slowID] = activeQueryRecord{ClientRequestID: call.ClientRequestID, Cancel: ch}
		edge.mu.Unlock()
		slowStarted <- struct{}{}
		select {
		case <-ch:
			edge.writeError(w, http.StatusOK+199, "QUERY_CANCELLED", "57014", "The statement was cancelled.", slowID)
		case <-r.Context().Done():
			// The sidecar aborted the local wait or the test failed and the
			// client connection closed; never leave httptest.Close blocked.
			return
		}
	}
	addr := newTestServer(t, edge.URL, Options{PageSize: 10, CancelLookupTimeout: 150 * time.Millisecond})
	t.Cleanup(func() { edge.releaseActive(slowID) })
	fc := newTestClient(t, addr)
	ctx := authContext("pat-nocancel")
	info, err := fc.Execute(ctx, "SELECT SLOW")
	if err != nil {
		t.Fatal(err)
	}
	doGetErr := make(chan error, 1)
	go func() {
		rdr, err := fc.DoGet(ctx, info.Endpoint[0].Ticket)
		if err == nil {
			for rdr.Next() {
			}
			err = rdr.Err()
			rdr.Release()
		}
		doGetErr <- err
	}()
	select {
	case <-slowStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("slow query did not start")
	}
	res, err := fc.CancelFlightInfo(ctx, &flight.CancelFlightInfoRequest{Info: info})
	if status.Code(err) != codes.FailedPrecondition {
		t.Fatalf("expected FailedPrecondition, got result=%v err=%v", res, err)
	}
	if !strings.Contains(err.Error(), "refusing to cancel another query") {
		t.Fatalf("unexpected cancel error: %v", err)
	}
	if cancelSQLSeen.Load() {
		t.Fatal("sidecar sent SYSTEM$CANCEL_QUERY without a unique client_request_id match")
	}
	select {
	case err := <-doGetErr:
		if status.Code(err) != codes.Canceled {
			t.Fatalf("expected local cancellation, got %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("local DoGet wait was not interrupted")
	}
	// Release the synthetic slow handler without cancelling it through SQL.
	edge.releaseActive(slowID)
}

func TestPreparedStatementAndUpdate(t *testing.T) {
	edge := newMockEdge(t)
	edge.setToken("pat-prep", true)
	querySchema := arrow.NewSchema([]arrow.Field{{Name: "X", Type: arrow.PrimitiveTypes.Int64}}, nil)
	updateSchema := arrow.NewSchema([]arrow.Field{{Name: "number of rows inserted", Type: arrow.PrimitiveTypes.Int64}}, nil)
	edge.sqlFn = func(w http.ResponseWriter, _ *http.Request, _ string, sql string, _ int) {
		switch sql {
		case "SELECT PREP":
			edge.recordAudit(sql, "SUCCESS", "44444444-4444-4444-8444-444444444444")
			writeArrow(w, ipcStream(t, querySchema, []int64{9}), map[string]string{
				"x-shirokuma-query-id": "44444444-4444-4444-8444-444444444444",
			})
		case "INSERT INTO T VALUES (1)":
			edge.recordAudit(sql, "SUCCESS", "55555555-5555-4555-8555-555555555555")
			writeArrow(w, ipcStream(t, updateSchema, []int64{7}), map[string]string{
				"x-shirokuma-query-id": "55555555-5555-4555-8555-555555555555",
			})
		default:
			edge.writeError(w, http.StatusBadRequest, "SYNTAX_ERROR", "42000", "unexpected SQL", "")
		}
	}
	addr := newTestServer(t, edge.URL, Options{PageSize: 10})
	fc := newTestClient(t, addr)
	ctx := authContext("pat-prep")

	prep, err := fc.Prepare(ctx, "SELECT PREP")
	if err != nil {
		t.Fatal(err)
	}
	info, err := prep.Execute(ctx)
	if err != nil {
		t.Fatal(err)
	}
	_, rows := readInt64Column(t, fc, ctx, info.Endpoint[0].Ticket)
	if len(rows) != 1 || rows[0] != 9 {
		t.Fatalf("unexpected prepared result: %v", rows)
	}
	if err := prep.Close(ctx); err != nil {
		t.Fatal(err)
	}

	affected, err := fc.ExecuteUpdate(ctx, "INSERT INTO T VALUES (1)")
	if err != nil {
		t.Fatal(err)
	}
	if affected != 7 {
		t.Fatalf("unexpected affected rows: %d", affected)
	}
	edge.mu.Lock()
	defer edge.mu.Unlock()
	if len(edge.sqlCalls) != 2 {
		t.Fatalf("expected two SQL calls, got %+v", edge.sqlCalls)
	}
	for _, call := range edge.sqlCalls {
		if call.Token != "pat-prep" {
			t.Fatalf("SQL call used wrong token: %+v", call)
		}
	}
}

func TestInvalidPageLinkRejectedWithoutForwardingToken(t *testing.T) {
	var called atomic.Bool
	external := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		called.Store(true)
		w.WriteHeader(http.StatusOK)
	}))
	defer external.Close()

	edge := newMockEdge(t)
	edge.setToken("pat-page", true)
	schema := arrow.NewSchema([]arrow.Field{{Name: "X", Type: arrow.PrimitiveTypes.Int64}}, nil)
	edge.sqlFn = func(w http.ResponseWriter, _ *http.Request, _ string, _ string, _ int) {
		writeArrow(w, ipcStream(t, schema, []int64{1}), map[string]string{
			"x-shirokuma-query-id":  "66666666-6666-4666-8666-666666666666",
			"x-shirokuma-next-page": external.URL + "/v1/query-results/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/66666666-6666-4666-8666-666666666666/pages/1",
		})
	}
	addr := newTestServer(t, edge.URL, Options{PageSize: 10})
	fc := newTestClient(t, addr)
	ctx := authContext("pat-page")
	info, err := fc.Execute(ctx, "SELECT PAGED")
	if err != nil {
		t.Fatal(err)
	}
	rdr, err := fc.DoGet(ctx, info.Endpoint[0].Ticket)
	if err != nil {
		t.Fatal(err)
	}
	for rdr.Next() {
	}
	readErr := rdr.Err()
	rdr.Release()
	if readErr == nil || !strings.Contains(readErr.Error(), "page link must be relative") {
		t.Fatalf("expected invalid page link error, got %v", readErr)
	}
	if called.Load() {
		t.Fatal("sidecar forwarded the PAT to an external URL")
	}
	_, _, pageCalls := edge.counts()
	if pageCalls != 0 {
		t.Fatalf("unexpected page requests: %d", pageCalls)
	}
}

func TestServerOptionsAndTTLCleanup(t *testing.T) {
	if _, err := NewServer("http://example.com", Options{}); err == nil {
		t.Fatal("expected non-loopback edge URL to fail")
	}
	if _, err := NewServer("http://127.0.0.1:1", Options{PageSize: 65537}); err == nil {
		t.Fatal("expected invalid page size to fail")
	}
	if _, err := NewServer("http://127.0.0.1:1", Options{TTL: -1}); err == nil {
		t.Fatal("expected negative TTL to fail")
	}
	edge := newMockEdge(t)
	edge.setToken("pat-ttl", true)
	edge.sqlFn = func(w http.ResponseWriter, _ *http.Request, _ string, _ string, _ int) {
		edge.writeError(w, http.StatusBadRequest, "SYNTAX_ERROR", "42000", "should not execute", "")
	}
	addr := newTestServer(t, edge.URL, Options{PageSize: 10, TTL: 30 * time.Millisecond, CleanupInterval: 10 * time.Millisecond})
	fc := newTestClient(t, addr)
	ctx := authContext("pat-ttl")
	info, err := fc.Execute(ctx, "SELECT TTL")
	if err != nil {
		t.Fatal(err)
	}
	time.Sleep(100 * time.Millisecond)
	if _, err := fc.DoGet(ctx, info.Endpoint[0].Ticket); status.Code(err) != codes.NotFound {
		t.Fatalf("expired statement ticket: got %v", err)
	}
	_, sqlCalls, _ := edge.counts()
	if sqlCalls != 0 {
		t.Fatalf("expired ticket executed SQL: %d", sqlCalls)
	}
}
