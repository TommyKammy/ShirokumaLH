package main

import (
	"context"
	"crypto/rand"
	"crypto/subtle"
	"encoding/base64"
	"errors"
	"fmt"
	"io"
	"regexp"
	"strings"
	"sync"
	"time"

	"github.com/apache/arrow-go/v18/arrow"
	"github.com/apache/arrow-go/v18/arrow/flight"
	"github.com/apache/arrow-go/v18/arrow/flight/flightsql"
	"github.com/apache/arrow-go/v18/arrow/ipc"
	"github.com/apache/arrow-go/v18/arrow/memory"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
)

var bearerRE = regexp.MustCompile(`^Bearer\s+(\S+)$`)

type authContextKey struct{}

type authInfo struct {
	token string
	hash  [32]byte
}

func tokenFromContext(ctx context.Context) (string, bool) {
	info, ok := ctx.Value(authContextKey{}).(authInfo)
	if !ok || info.token == "" {
		return "", false
	}
	return info.token, true
}

func bearerFromIncomingContext(ctx context.Context) (string, error) {
	md, ok := metadata.FromIncomingContext(ctx)
	if !ok {
		return "", status.Error(codes.Unauthenticated, "UNAUTHENTICATED: authorization metadata is required")
	}
	values := md.Get("authorization")
	if len(values) != 1 {
		return "", status.Error(codes.Unauthenticated, "UNAUTHENTICATED: exactly one authorization metadata value is required")
	}
	m := bearerRE.FindStringSubmatch(values[0])
	if m == nil || m[1] == "" {
		return "", status.Error(codes.Unauthenticated, "UNAUTHENTICATED: Authorization Bearer token is required")
	}
	return m[1], nil
}

// Options configures the Flight SQL sidecar.
type Options struct {
	PageSize            int
	TTL                 time.Duration
	CleanupInterval     time.Duration
	CancelLookupTimeout time.Duration
	Now                 func() time.Time
}

type stmtState int

const (
	stmtNew stmtState = iota
	stmtExecuting
	stmtStreaming
	stmtDone
)

type statementEntry struct {
	handle          string
	tokenHash       [32]byte
	sql             string
	clientRequestID string
	createdAt       time.Time

	mu               sync.Mutex
	state            stmtState
	canceled         bool
	completed        bool
	cancelDispatched bool
	queryID          string
	cancelStream     context.CancelFunc
}

func (e *statementEntry) setQueryID(id string) {
	if id == "" {
		return
	}
	e.mu.Lock()
	if e.queryID == "" || e.queryID == id {
		e.queryID = id
	}
	e.mu.Unlock()
}

func (e *statementEntry) setCancelStream(cancel context.CancelFunc) {
	e.mu.Lock()
	e.cancelStream = cancel
	e.mu.Unlock()
}

func (e *statementEntry) setStreaming() {
	e.mu.Lock()
	if e.state != stmtDone {
		e.state = stmtStreaming
	}
	e.mu.Unlock()
}

func (e *statementEntry) isCanceled() bool {
	e.mu.Lock()
	defer e.mu.Unlock()
	return e.canceled
}

func (e *statementEntry) markDone() {
	e.mu.Lock()
	e.state = stmtDone
	e.completed = true
	e.cancelStream = nil
	e.mu.Unlock()
}

type preparedEntry struct {
	handle    string
	tokenHash [32]byte
	sql       string
	createdAt time.Time
}

// Server implements flightsql.Server by forwarding to the local Native edge.
type Server struct {
	flightsql.BaseServer

	client              *EdgeClient
	pageSize            int
	ttl                 time.Duration
	cleanupInterval     time.Duration
	cancelLookupTimeout time.Duration
	now                 func() time.Time

	mu         sync.Mutex
	statements map[string]*statementEntry
	prepared   map[string]*preparedEntry
	closed     bool

	closeOnce sync.Once
	stop      chan struct{}
	done      chan struct{}
}

// NewServer creates a Flight SQL server for the given local edge URL.
func NewServer(edgeURL string, opts Options) (*Server, error) {
	client, err := newEdgeClient(edgeURL)
	if err != nil {
		return nil, err
	}
	return NewServerWithClient(client, opts)
}

// NewServerWithClient creates a Flight SQL server using an existing client.
func NewServerWithClient(client *EdgeClient, opts Options) (*Server, error) {
	if opts.TTL == 0 {
		opts.TTL = time.Hour
	}
	if opts.TTL < 0 {
		return nil, fmt.Errorf("ttl must not be negative")
	}
	if opts.CleanupInterval == 0 {
		opts.CleanupInterval = 30 * time.Second
		if opts.TTL < opts.CleanupInterval {
			opts.CleanupInterval = opts.TTL
		}
		if opts.CleanupInterval < 10*time.Millisecond {
			opts.CleanupInterval = 10 * time.Millisecond
		}
	}
	if opts.CleanupInterval < 0 {
		return nil, fmt.Errorf("cleanup interval must not be negative")
	}
	if opts.CancelLookupTimeout == 0 {
		opts.CancelLookupTimeout = 2 * time.Second
	}
	if opts.CancelLookupTimeout < 0 {
		return nil, fmt.Errorf("cancel lookup timeout must not be negative")
	}
	if opts.Now == nil {
		opts.Now = time.Now
	}
	if opts.PageSize < 0 || opts.PageSize > 65536 {
		return nil, fmt.Errorf("page size must be between 0 and 65536")
	}
	s := &Server{
		client:              client,
		pageSize:            opts.PageSize,
		ttl:                 opts.TTL,
		cleanupInterval:     opts.CleanupInterval,
		cancelLookupTimeout: opts.CancelLookupTimeout,
		now:                 opts.Now,
		statements:          make(map[string]*statementEntry),
		prepared:            make(map[string]*preparedEntry),
		stop:                make(chan struct{}),
		done:                make(chan struct{}),
	}
	s.BaseServer.Alloc = memory.DefaultAllocator
	if err := s.registerSqlInfo(); err != nil {
		return nil, err
	}
	go s.cleanupLoop()
	return s, nil
}

// Close stops the cleanup loop and cancels in-flight statement streams.
func (s *Server) Close() {
	s.closeOnce.Do(func() {
		s.mu.Lock()
		s.closed = true
		for _, e := range s.statements {
			e.mu.Lock()
			if e.cancelStream != nil {
				e.cancelStream()
			}
			e.mu.Unlock()
		}
		s.mu.Unlock()
		close(s.stop)
		<-s.done
	})
}

func (s *Server) cleanupLoop() {
	defer close(s.done)
	ticker := time.NewTicker(s.cleanupInterval)
	defer ticker.Stop()
	for {
		select {
		case <-s.stop:
			return
		case <-ticker.C:
			s.cleanupExpired()
		}
	}
}

func (s *Server) cleanupExpired() {
	now := s.now()
	cutoff := now.Add(-s.ttl)
	var cancelFns []context.CancelFunc
	s.mu.Lock()
	for handle, e := range s.statements {
		if e.createdAt.Before(cutoff) {
			e.mu.Lock()
			if e.cancelStream != nil {
				cancelFns = append(cancelFns, e.cancelStream)
			}
			e.completed = true
			e.state = stmtDone
			e.mu.Unlock()
			delete(s.statements, handle)
		}
	}
	for handle, p := range s.prepared {
		if p.createdAt.Before(cutoff) {
			delete(s.prepared, handle)
		}
	}
	s.mu.Unlock()
	for _, cancel := range cancelFns {
		cancel()
	}
}

func (s *Server) removeStatement(handle string) {
	s.mu.Lock()
	delete(s.statements, handle)
	s.mu.Unlock()
}

func (s *Server) finishStatement(handle string) {
	s.mu.Lock()
	if e := s.statements[handle]; e != nil {
		e.markDone()
		delete(s.statements, handle)
	}
	s.mu.Unlock()
}

func newHandle() (string, error) {
	buf := make([]byte, 24)
	if _, err := rand.Read(buf); err != nil {
		return "", err
	}
	return base64.RawURLEncoding.EncodeToString(buf), nil
}

func newStatementEntry(token, sql string) (*statementEntry, error) {
	handle, err := newHandle()
	if err != nil {
		return nil, err
	}
	requestID, err := newLowerUUIDv4()
	if err != nil {
		return nil, err
	}
	return &statementEntry{
		handle:          handle,
		tokenHash:       tokenHash(token),
		sql:             sql,
		clientRequestID: requestID,
		createdAt:       time.Now(),
		state:           stmtNew,
	}, nil
}

// UnaryInterceptor authenticates every unary Flight RPC against the edge.
func (s *Server) UnaryInterceptor(ctx context.Context, req any, _ *grpc.UnaryServerInfo, handler grpc.UnaryHandler) (any, error) {
	ctx, err := s.authenticateContext(ctx, true)
	if err != nil {
		return nil, err
	}
	return handler(ctx, req)
}

type authServerStream struct {
	grpc.ServerStream
	ctx context.Context
}

func (s *authServerStream) Context() context.Context { return s.ctx }

// StreamInterceptor authenticates every streaming Flight RPC against the edge.
// DoAction carries the action type in its first message, so the wrapper
// verifies each action separately and permits ClosePreparedStatement cleanup
// even after a PAT is revoked or expired.
func (s *Server) StreamInterceptor(srv any, ss grpc.ServerStream, info *grpc.StreamServerInfo, handler grpc.StreamHandler) error {
	verify := info == nil || info.FullMethod != "/arrow.flight.protocol.FlightService/DoAction"
	ctx, err := s.authenticateContext(ss.Context(), verify)
	if err != nil {
		return err
	}
	return handler(srv, &authServerStream{ServerStream: ss, ctx: ctx})
}

func (s *Server) authenticateContext(ctx context.Context, verify bool) (context.Context, error) {
	token, err := bearerFromIncomingContext(ctx)
	if err != nil {
		return nil, err
	}
	if verify {
		if err := s.client.VerifyToken(ctx, token); err != nil {
			return nil, mapContextOrEdgeError(ctx, err)
		}
	}
	info := authInfo{token: token, hash: tokenHash(token)}
	return context.WithValue(ctx, authContextKey{}, info), nil
}

type authFlightServer struct {
	flight.FlightServer
	srv *Server
}

func (a *authFlightServer) DoAction(action *flight.Action, stream flight.FlightService_DoActionServer) error {
	token, ok := tokenFromContext(stream.Context())
	if !ok {
		return status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	err := a.srv.client.VerifyToken(stream.Context(), token)
	if err != nil {
		if action == nil || action.Type != flightsql.ClosePreparedStatementActionType {
			return mapContextOrEdgeError(stream.Context(), err)
		}
		// Closing a local prepared handle is cleanup; ownership is still
		// checked by token hash in ClosePreparedStatement.
	}
	return a.FlightServer.DoAction(action, stream)
}

// GRPCServer builds a gRPC server with auth interceptors and the Flight SQL service.
func (s *Server) GRPCServer() *grpc.Server {
	gs := grpc.NewServer(
		grpc.UnaryInterceptor(s.UnaryInterceptor),
		grpc.StreamInterceptor(s.StreamInterceptor),
	)
	base := flightsql.NewFlightServerWithAllocator(s, memory.DefaultAllocator)
	flight.RegisterFlightServiceServer(gs, &authFlightServer{FlightServer: base, srv: s})
	return gs
}

func (s *Server) registerSqlInfo() error {
	values := []struct {
		id    flightsql.SqlInfo
		value any
	}{
		{flightsql.SqlInfoFlightSqlServerName, "ShirokumaLH Flight SQL"},
		{flightsql.SqlInfoFlightSqlServerVersion, "3c-03"},
		{flightsql.SqlInfoFlightSqlServerArrowVersion, arrow.PkgVersion},
		{flightsql.SqlInfoFlightSqlServerReadOnly, false},
		{flightsql.SqlInfoFlightSqlServerSql, true},
		{flightsql.SqlInfoFlightSqlServerSubstrait, false},
		{flightsql.SqlInfoFlightSqlServerTransaction, int32(flightsql.SqlTransactionNone)},
		{flightsql.SqlInfoFlightSqlServerCancel, true},
		{flightsql.SqlInfoFlightSqlServerStatementTimeout, int32(0)},
		{flightsql.SqlInfoFlightSqlServerTransactionTimeout, int32(0)},
		{flightsql.SqlInfoFlightSqlServerBulkIngestion, false},
		{flightsql.SqlInfoFlightSqlServerIngestTransactionsSupported, false},
		{flightsql.SqlInfoDDLCatalog, true},
		{flightsql.SqlInfoDDLSchema, true},
		{flightsql.SqlInfoDDLTable, true},
		{flightsql.SqlInfoIdentifierQuoteChar, "\""},
		{flightsql.SqlInfoIdentifierCase, int32(flightsql.SqlCaseSensitivityUpperCase)},
		{flightsql.SqlInfoQuotedIdentifierCase, int32(flightsql.SqlCaseSensitivityCaseInsensitive)},
		{flightsql.SqlInfoSupportsColumnAliasing, true},
		{flightsql.SqlInfoSearchStringEscape, "\\"},
		{flightsql.SqlInfoSchemaTerm, "SCHEMA"},
		{flightsql.SqlInfoCatalogTerm, "DATABASE"},
		{flightsql.SqlInfoCatalogAtStart, true},
		{flightsql.SqlInfoTransactionsSupported, false},
		{flightsql.SqlInfoDefaultTransactionIsolation, int32(0)},
	}
	for _, entry := range values {
		if err := s.RegisterSqlInfo(entry.id, entry.value); err != nil {
			return err
		}
	}
	return nil
}

func (s *Server) flightInfoForSchema(desc *flight.FlightDescriptor, schema *arrow.Schema) *flight.FlightInfo {
	return &flight.FlightInfo{
		Endpoint:         []*flight.FlightEndpoint{{Ticket: &flight.Ticket{Ticket: desc.Cmd}}},
		FlightDescriptor: desc,
		Schema:           flight.SerializeSchema(schema, memory.DefaultAllocator),
		TotalRecords:     -1,
		TotalBytes:       -1,
	}
}

func (s *Server) statementFlightInfo(desc *flight.FlightDescriptor, handle string) (*flight.FlightInfo, error) {
	ticket, err := flightsql.CreateStatementQueryTicket([]byte(handle))
	if err != nil {
		return nil, status.Errorf(codes.Internal, "failed to build statement ticket: %v", err)
	}
	return &flight.FlightInfo{
		Endpoint:         []*flight.FlightEndpoint{{Ticket: &flight.Ticket{Ticket: ticket}}},
		FlightDescriptor: desc,
		TotalRecords:     -1,
		TotalBytes:       -1,
	}, nil
}

// GetFlightInfoStatement creates an opaque statement handle. Execution is
// deferred to DoGet so the query can be canceled while it is running.
func (s *Server) GetFlightInfoStatement(ctx context.Context, cmd flightsql.StatementQuery, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	if len(cmd.GetTransactionId()) > 0 {
		return nil, status.Error(codes.InvalidArgument, "transactions are not supported")
	}
	query := cmd.GetQuery()
	entry, err := newStatementEntry(token, query)
	if err != nil {
		return nil, status.Errorf(codes.Internal, "could not create statement handle: %v", err)
	}
	entry.createdAt = s.now()
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return nil, status.Error(codes.Unavailable, "server is shutting down")
	}
	s.statements[entry.handle] = entry
	s.mu.Unlock()
	info, err := s.statementFlightInfo(desc, entry.handle)
	if err != nil {
		s.removeStatement(entry.handle)
		return nil, err
	}
	return info, nil
}

func (s *Server) claimStatement(handle, token string) (*statementEntry, error) {
	s.mu.Lock()
	entry := s.statements[handle]
	s.mu.Unlock()
	if entry == nil {
		return nil, status.Error(codes.NotFound, "statement handle not found")
	}
	hash := tokenHash(token)
	if subtle.ConstantTimeCompare(entry.tokenHash[:], hash[:]) != 1 {
		return nil, status.Error(codes.NotFound, "statement handle not found")
	}
	entry.mu.Lock()
	defer entry.mu.Unlock()
	if entry.canceled {
		return nil, status.Error(codes.Canceled, "QUERY_CANCELLED (SQLSTATE 57014): The statement was cancelled.")
	}
	if entry.state != stmtNew {
		return nil, status.Error(codes.FailedPrecondition, "statement result was already requested")
	}
	entry.state = stmtExecuting
	return entry, nil
}

func (s *Server) DoGetStatement(ctx context.Context, cmd flightsql.StatementQueryTicket) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	handle := string(cmd.GetStatementHandle())
	entry, err := s.claimStatement(handle, token)
	if err != nil {
		return nil, nil, err
	}
	schema, ch, err := s.executeStatementStream(ctx, token, entry)
	if err != nil {
		s.removeStatement(handle)
		return nil, nil, err
	}
	return schema, ch, nil
}

func canceledStatementError() error {
	return status.Error(codes.Canceled, "QUERY_CANCELLED (SQLSTATE 57014): The statement was cancelled.")
}

func (s *Server) mapStatementError(ctx context.Context, entry *statementEntry, err error) error {
	if entry != nil && entry.isCanceled() {
		return canceledStatementError()
	}
	var edgeErr *EdgeError
	if errors.As(err, &edgeErr) && strings.EqualFold(edgeErr.Code, "QUERY_CANCELLED") {
		return status.Error(codes.Canceled, edgeErr.Error())
	}
	return mapContextOrEdgeError(ctx, err)
}

func (s *Server) executeStatementStream(ctx context.Context, token string, entry *statementEntry) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	if ctx.Err() != nil {
		return nil, nil, mapContextOrEdgeError(ctx, ctx.Err())
	}
	opCtx, cancel := context.WithCancel(ctx)
	entry.setCancelStream(cancel)
	if entry.isCanceled() {
		cancel()
		return nil, nil, canceledStatementError()
	}
	resp, err := s.client.SQL(opCtx, token, entry.sql, s.pageSize, entry.clientRequestID)
	if resp != nil {
		entry.setQueryID(resp.QueryID)
	}
	if err != nil {
		cancel()
		if entry.isCanceled() {
			return nil, nil, canceledStatementError()
		}
		if ctx.Err() != nil {
			s.cancelEdgeBestEffort(token, entry)
		}
		return nil, nil, s.mapStatementError(ctx, entry, err)
	}
	if entry.isCanceled() {
		resp.Close()
		cancel()
		return nil, nil, canceledStatementError()
	}
	if ctx.Err() != nil {
		resp.Close()
		cancel()
		s.cancelEdgeBestEffort(token, entry)
		return nil, nil, s.mapStatementError(ctx, entry, ctx.Err())
	}
	if resp.JSON != nil {
		defer resp.Close()
		batch, schema, convErr := jsonResultToBatch(resp.JSON)
		if convErr != nil {
			cancel()
			return nil, nil, status.Errorf(codes.Internal, "invalid edge control result: %v", convErr)
		}
		ch := make(chan flight.StreamChunk, 1)
		ch <- flight.StreamChunk{Data: batch}
		close(ch)
		cancel()
		s.finishStatement(entry.handle)
		return schema, ch, nil
	}
	if resp.ArrowBody == nil {
		cancel()
		return nil, nil, status.Error(codes.Internal, "edge returned an empty SQL response")
	}
	reader, err := ipc.NewReader(resp.ArrowBody, ipc.WithAllocator(memory.DefaultAllocator))
	if err != nil {
		resp.Close()
		cancel()
		if entry.isCanceled() {
			return nil, nil, canceledStatementError()
		}
		if ctx.Err() != nil {
			s.cancelEdgeBestEffort(token, entry)
			return nil, nil, mapContextOrEdgeError(ctx, ctx.Err())
		}
		return nil, nil, status.Errorf(codes.Internal, "invalid Arrow IPC stream from edge: %v", err)
	}
	schema := reader.Schema()
	if schema == nil {
		reader.Release()
		resp.Close()
		cancel()
		return nil, nil, status.Error(codes.Internal, "edge Arrow IPC stream is missing a schema")
	}
	entry.setStreaming()
	if entry.isCanceled() {
		reader.Release()
		resp.Close()
		cancel()
		return nil, nil, canceledStatementError()
	}
	if ctx.Err() != nil {
		reader.Release()
		resp.Close()
		cancel()
		s.cancelEdgeBestEffort(token, entry)
		return nil, nil, mapContextOrEdgeError(ctx, ctx.Err())
	}
	ch := make(chan flight.StreamChunk)
	go s.streamPages(ctx, opCtx, cancel, entry, token, reader, resp, schema, ch)
	return schema, ch, nil
}

func sendChunkError(ch chan<- flight.StreamChunk, parent context.Context, err error) {
	select {
	case ch <- flight.StreamChunk{Err: err}:
	case <-parent.Done():
	}
}

func (s *Server) streamPages(parent context.Context, opCtx context.Context, cancel context.CancelFunc, entry *statementEntry, token string, reader *ipc.Reader, resp *SQLResponse, schema *arrow.Schema, ch chan flight.StreamChunk) {
	defer close(ch)
	defer s.finishStatement(entry.handle)
	defer cancel()
	defer func() {
		if parent.Err() != nil && !entry.isCanceled() {
			s.cancelEdgeBestEffort(token, entry)
		}
	}()

	currentReader := reader
	var currentCloser io.Closer = resp.ArrowBody
	nextLink := resp.NextPage
	closeCurrent := func() {
		if currentReader != nil {
			currentReader.Release()
			currentReader = nil
		}
		if currentCloser != nil {
			_ = currentCloser.Close()
			currentCloser = nil
		}
	}
	defer closeCurrent()

	for {
		for currentReader.Next() {
			rec := currentReader.RecordBatch()
			rec.Retain()
			if entry.isCanceled() {
				rec.Release()
				closeCurrent()
				sendChunkError(ch, parent, canceledStatementError())
				return
			}
			select {
			case ch <- flight.StreamChunk{Data: rec}:
			case <-opCtx.Done():
				rec.Release()
				closeCurrent()
				if entry.isCanceled() {
					sendChunkError(ch, parent, canceledStatementError())
				} else if parent.Err() == nil {
					sendChunkError(ch, parent, mapContextOrEdgeError(parent, opCtx.Err()))
				}
				return
			case <-parent.Done():
				rec.Release()
				closeCurrent()
				return
			}
		}
		if err := currentReader.Err(); err != nil {
			closeCurrent()
			if entry.isCanceled() {
				sendChunkError(ch, parent, canceledStatementError())
			} else if parent.Err() == nil {
				sendChunkError(ch, parent, status.Errorf(codes.Internal, "could not read Arrow IPC stream: %v", err))
			}
			return
		}
		closeCurrent()
		nextLink = strings.TrimSpace(nextLink)
		if nextLink == "" {
			return
		}
		if entry.isCanceled() {
			sendChunkError(ch, parent, canceledStatementError())
			return
		}
		page, err := s.client.OpenPage(opCtx, token, nextLink)
		if err != nil {
			if entry.isCanceled() {
				sendChunkError(ch, parent, canceledStatementError())
			} else if parent.Err() == nil {
				sendChunkError(ch, parent, s.mapStatementError(parent, entry, err))
			}
			return
		}
		if page.QueryID != "" {
			entry.mu.Lock()
			if entry.queryID != "" && !strings.EqualFold(entry.queryID, page.QueryID) {
				entry.mu.Unlock()
				page.Close()
				sendChunkError(ch, parent, status.Error(codes.Internal, "edge page query id changed"))
				return
			}
			entry.queryID = page.QueryID
			entry.mu.Unlock()
		}
		pageReader, err := ipc.NewReader(page.Body, ipc.WithSchema(schema), ipc.WithAllocator(memory.DefaultAllocator))
		if err != nil {
			page.Close()
			if entry.isCanceled() {
				sendChunkError(ch, parent, canceledStatementError())
			} else if parent.Err() == nil {
				sendChunkError(ch, parent, status.Errorf(codes.DataLoss, "invalid Arrow IPC page from edge: %v", err))
			}
			return
		}
		currentReader = pageReader
		currentCloser = page.Body
		nextLink = page.NextPage
	}
}

func (s *Server) cancelEdgeBestEffort(token string, entry *statementEntry) {
	if token == "" || entry == nil {
		return
	}
	entry.mu.Lock()
	if entry.cancelDispatched {
		entry.mu.Unlock()
		return
	}
	entry.cancelDispatched = true
	queryID := entry.queryID
	entry.mu.Unlock()
	go func() {
		ctx, cancel := newCancelTimeoutContext()
		defer cancel()
		if queryID != "" {
			_ = s.client.CancelQuery(ctx, token, queryID)
			return
		}
		_ = s.cancelByActiveLookup(ctx, token, entry)
	}()
}

// cancelByActiveLookup cancels only the active query whose client_request_id
// exactly matches this statement's own ID. Missing or ambiguous matches never
// cancel an unrelated query.
func (s *Server) cancelByActiveLookup(ctx context.Context, token string, entry *statementEntry) error {
	id := entry.clientRequestID
	if id == "" {
		return status.Error(codes.FailedPrecondition, "INTERNAL_ERROR: statement has no client_request_id; refusing to cancel")
	}
	ticker := time.NewTicker(50 * time.Millisecond)
	defer ticker.Stop()
	for {
		queries, err := s.client.ActiveQueries(ctx, token)
		if err != nil {
			if errors.Is(err, context.DeadlineExceeded) || errors.Is(ctx.Err(), context.DeadlineExceeded) {
				return status.Error(codes.FailedPrecondition, "INTERNAL_ERROR: active query could not be uniquely identified for client_request_id; refusing to cancel another query")
			}
			return mapContextOrEdgeError(ctx, err)
		}
		queryID, match := matchActiveQuery(queries, id)
		switch match {
		case activeAmbiguousMatch:
			return status.Error(codes.FailedPrecondition, "INTERNAL_ERROR: multiple active queries match client_request_id; refusing to cancel")
		case activeUniqueMatch:
			if err := s.client.CancelQuery(ctx, token, queryID); err != nil {
				var edgeErr *EdgeError
				if errors.As(err, &edgeErr) && strings.EqualFold(edgeErr.Code, "OBJECT_NOT_FOUND") {
					return status.Error(codes.FailedPrecondition, "INTERNAL_ERROR: active query disappeared before cancel; refusing to cancel another query")
				}
				return mapContextOrEdgeError(ctx, err)
			}
			entry.setQueryID(queryID)
			return nil
		}
		select {
		case <-ctx.Done():
			return status.Error(codes.FailedPrecondition, "INTERNAL_ERROR: active query could not be uniquely identified for client_request_id; refusing to cancel another query")
		case <-ticker.C:
		}
	}
}

type cancelSnapshot struct {
	found        bool
	already      bool
	state        stmtState
	entry        *statementEntry
	queryID      string
	cancelStream context.CancelFunc
}

func (s *Server) beginCancel(handle, token string) cancelSnapshot {
	s.mu.Lock()
	entry := s.statements[handle]
	s.mu.Unlock()
	if entry == nil {
		return cancelSnapshot{found: false}
	}
	hash := tokenHash(token)
	if subtle.ConstantTimeCompare(entry.tokenHash[:], hash[:]) != 1 {
		return cancelSnapshot{found: false}
	}
	entry.mu.Lock()
	defer entry.mu.Unlock()
	if entry.state == stmtDone || entry.completed {
		return cancelSnapshot{found: true, state: stmtDone}
	}
	if entry.canceled {
		return cancelSnapshot{found: true, already: true, state: entry.state,
			entry: entry, queryID: entry.queryID}
	}
	entry.canceled = true
	entry.cancelDispatched = true
	return cancelSnapshot{
		found:        true,
		state:        entry.state,
		entry:        entry,
		queryID:      entry.queryID,
		cancelStream: entry.cancelStream,
	}
}

func (s *Server) cancelByHandle(ctx context.Context, handle, token string) (flight.CancelStatus, error) {
	snap := s.beginCancel(handle, token)
	if !snap.found || snap.state == stmtDone {
		return flight.CancelStatusNotCancellable, nil
	}
	if snap.already {
		if snap.state == stmtNew {
			return flight.CancelStatusCancelled, nil
		}
		return flight.CancelStatusCancelling, nil
	}
	if snap.state == stmtNew {
		return flight.CancelStatusCancelled, nil
	}
	if snap.state == stmtStreaming {
		if snap.cancelStream != nil {
			snap.cancelStream()
		}
		return flight.CancelStatusCancelled, nil
	}
	// The statement is executing on the edge.
	if snap.queryID != "" {
		cancelCtx, cancel := newCancelTimeoutContext()
		defer cancel()
		err := s.client.CancelQuery(cancelCtx, token, snap.queryID)
		if err == nil {
			return flight.CancelStatusCancelled, nil
		}
		var edgeErr *EdgeError
		if !errors.As(err, &edgeErr) || !strings.EqualFold(edgeErr.Code, "OBJECT_NOT_FOUND") {
			if snap.cancelStream != nil {
				snap.cancelStream()
			}
			return flight.CancelStatusNotCancellable, mapContextOrEdgeError(cancelCtx, err)
		}
		if snap.cancelStream != nil {
			snap.cancelStream()
		}
		return flight.CancelStatusCancelled, nil
	}
	lookupCtx, cancel := context.WithTimeout(context.Background(), s.cancelLookupTimeout)
	err := s.cancelByActiveLookup(lookupCtx, token, snap.entry)
	cancel()
	if err == nil {
		return flight.CancelStatusCancelled, nil
	}
	if snap.cancelStream != nil {
		snap.cancelStream()
	}
	return flight.CancelStatusNotCancellable, err
}

func handleFromFlightInfo(info *flight.FlightInfo) string {
	if info == nil || len(info.Endpoint) == 0 || info.Endpoint[0] == nil || info.Endpoint[0].Ticket == nil {
		return ""
	}
	ticket, err := flightsql.GetStatementQueryTicket(info.Endpoint[0].Ticket)
	if err != nil {
		return ""
	}
	return string(ticket.GetStatementHandle())
}

// CancelQuery is the legacy CancelQuery Flight SQL action.
func (s *Server) CancelQuery(ctx context.Context, req flightsql.ActionCancelQueryRequest) (flightsql.CancelResult, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return flightsql.CancelResultUnspecified, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	handle := handleFromFlightInfo(req.GetInfo())
	if handle == "" {
		return flightsql.CancelResultNotCancellable, nil
	}
	st, err := s.cancelByHandle(ctx, handle, token)
	if err != nil {
		return flightsql.CancelResultUnspecified, err
	}
	switch st {
	case flight.CancelStatusCancelled:
		return flightsql.CancelResultCancelled, nil
	case flight.CancelStatusCancelling:
		return flightsql.CancelResultCancelling, nil
	default:
		return flightsql.CancelResultNotCancellable, nil
	}
}

// CancelFlightInfo cancels a statement using the standard Flight action.
func (s *Server) CancelFlightInfo(ctx context.Context, req *flight.CancelFlightInfoRequest) (flight.CancelFlightInfoResult, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return flight.CancelFlightInfoResult{Status: flight.CancelStatusNotCancellable}, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	handle := handleFromFlightInfo(req.Info)
	if handle == "" {
		return flight.CancelFlightInfoResult{Status: flight.CancelStatusNotCancellable}, nil
	}
	st, err := s.cancelByHandle(ctx, handle, token)
	if err != nil {
		return flight.CancelFlightInfoResult{Status: flight.CancelStatusNotCancellable}, err
	}
	return flight.CancelFlightInfoResult{Status: st}, nil
}

// DoPutCommandStatementUpdate executes an update statement and returns the
// affected row count reported by the edge result.
func (s *Server) DoPutCommandStatementUpdate(ctx context.Context, cmd flightsql.StatementUpdate) (int64, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return 0, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	if len(cmd.GetTransactionId()) > 0 {
		return 0, status.Error(codes.InvalidArgument, "transactions are not supported")
	}
	return s.executeUpdate(ctx, token, cmd.GetQuery())
}

func (s *Server) executeUpdate(ctx context.Context, token, sql string) (int64, error) {
	resp, err := s.client.SQL(ctx, token, sql, 0, "")
	if err != nil {
		return 0, mapContextOrEdgeError(ctx, err)
	}
	defer resp.Close()
	if resp.JSON != nil {
		return affectedRowsFromJSON(resp.JSON), nil
	}
	if resp.ArrowBody == nil {
		return 0, status.Error(codes.Internal, "edge returned an empty update response")
	}
	reader, err := ipc.NewReader(resp.ArrowBody, ipc.WithAllocator(memory.DefaultAllocator))
	if err != nil {
		return 0, status.Errorf(codes.Internal, "invalid Arrow IPC stream from edge: %v", err)
	}
	defer reader.Release()
	var total int64
	for reader.Next() {
		total += affectedRowsFromBatch(reader.RecordBatch())
	}
	if err := reader.Err(); err != nil {
		return 0, status.Errorf(codes.Internal, "reading edge update result: %v", err)
	}
	return total, nil
}

// CreatePreparedStatement stores SQL for a later Flight SQL execute.
func (s *Server) CreatePreparedStatement(ctx context.Context, req flightsql.ActionCreatePreparedStatementRequest) (flightsql.ActionCreatePreparedStatementResult, error) {
	var result flightsql.ActionCreatePreparedStatementResult
	token, ok := tokenFromContext(ctx)
	if !ok {
		return result, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	if len(req.GetTransactionId()) > 0 {
		return result, status.Error(codes.InvalidArgument, "transactions are not supported")
	}
	handle, err := newHandle()
	if err != nil {
		return result, status.Errorf(codes.Internal, "could not create prepared statement handle: %v", err)
	}
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return result, status.Error(codes.Unavailable, "server is shutting down")
	}
	s.prepared[handle] = &preparedEntry{handle: handle, tokenHash: tokenHash(token), sql: req.GetQuery(), createdAt: s.now()}
	s.mu.Unlock()
	result.Handle = []byte(handle)
	return result, nil
}

func (s *Server) lookupPrepared(handle, token string) (*preparedEntry, error) {
	s.mu.Lock()
	p := s.prepared[handle]
	s.mu.Unlock()
	if p == nil {
		return nil, status.Error(codes.NotFound, "prepared statement not found")
	}
	hash := tokenHash(token)
	if subtle.ConstantTimeCompare(p.tokenHash[:], hash[:]) != 1 {
		return nil, status.Error(codes.NotFound, "prepared statement not found")
	}
	return p, nil
}

// ClosePreparedStatement closes a prepared statement handle.
func (s *Server) ClosePreparedStatement(ctx context.Context, req flightsql.ActionClosePreparedStatementRequest) error {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	handle := string(req.GetPreparedStatementHandle())
	if _, err := s.lookupPrepared(handle, token); err != nil {
		return err
	}
	s.mu.Lock()
	delete(s.prepared, handle)
	s.mu.Unlock()
	return nil
}

func (s *Server) GetFlightInfoPreparedStatement(ctx context.Context, cmd flightsql.PreparedStatementQuery, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	handle := string(cmd.GetPreparedStatementHandle())
	prepared, err := s.lookupPrepared(handle, token)
	if err != nil {
		return nil, err
	}
	entry, err := newStatementEntry(token, prepared.sql)
	if err != nil {
		return nil, status.Errorf(codes.Internal, "could not create statement handle: %v", err)
	}
	entry.createdAt = s.now()
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return nil, status.Error(codes.Unavailable, "server is shutting down")
	}
	s.statements[entry.handle] = entry
	s.mu.Unlock()
	info, err := s.statementFlightInfo(desc, entry.handle)
	if err != nil {
		s.removeStatement(entry.handle)
		return nil, err
	}
	return info, nil
}

func checkNoParameters(rdr flight.MessageReader) error {
	if rdr == nil {
		return nil
	}
	for rdr.Next() {
		rec := rdr.RecordBatch()
		if rec != nil && rec.NumRows() > 0 {
			return status.Error(codes.InvalidArgument, "FEATURE_NOT_SUPPORTED: bound parameters are not supported")
		}
	}
	if err := rdr.Err(); err != nil {
		if errors.Is(err, io.EOF) {
			return nil
		}
		return status.Errorf(codes.InvalidArgument, "could not read bound parameters: %v", err)
	}
	return nil
}

// DoPutPreparedStatementQuery accepts only an empty parameter binding and
// echoes the prepared statement handle.
func (s *Server) DoPutPreparedStatementQuery(ctx context.Context, cmd flightsql.PreparedStatementQuery, rdr flight.MessageReader, _ flight.MetadataWriter) ([]byte, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	handle := string(cmd.GetPreparedStatementHandle())
	if _, err := s.lookupPrepared(handle, token); err != nil {
		return nil, err
	}
	if err := checkNoParameters(rdr); err != nil {
		return nil, err
	}
	return []byte(handle), nil
}

// DoPutPreparedStatementUpdate executes a prepared statement without bound
// parameters and returns affected rows.
func (s *Server) DoPutPreparedStatementUpdate(ctx context.Context, cmd flightsql.PreparedStatementUpdate, rdr flight.MessageReader) (int64, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return 0, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	prepared, err := s.lookupPrepared(string(cmd.GetPreparedStatementHandle()), token)
	if err != nil {
		return 0, err
	}
	if err := checkNoParameters(rdr); err != nil {
		return 0, err
	}
	return s.executeUpdate(ctx, token, prepared.sql)
}

// DoGetPreparedStatement executes a prepared statement ticket directly.
func (s *Server) DoGetPreparedStatement(ctx context.Context, cmd flightsql.PreparedStatementQuery) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	prepared, err := s.lookupPrepared(string(cmd.GetPreparedStatementHandle()), token)
	if err != nil {
		return nil, nil, err
	}
	entry, err := newStatementEntry(token, prepared.sql)
	if err != nil {
		return nil, nil, status.Errorf(codes.Internal, "could not create statement handle: %v", err)
	}
	entry.createdAt = s.now()
	entry.mu.Lock()
	entry.state = stmtExecuting
	entry.mu.Unlock()
	return s.executeStatementStream(ctx, token, entry)
}

// GetSchemaPreparedStatement reports that schema discovery is not available
// without executing the statement.
func (s *Server) GetSchemaPreparedStatement(ctx context.Context, _ flightsql.PreparedStatementQuery, _ *flight.FlightDescriptor) (*flight.SchemaResult, error) {
	if _, ok := tokenFromContext(ctx); !ok {
		return nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	return nil, status.Error(codes.Unimplemented, "schema is only available by executing the statement")
}

var _ flightsql.Server = (*Server)(nil)

type cancelQueryServer interface {
	CancelQuery(context.Context, flightsql.ActionCancelQueryRequest) (flightsql.CancelResult, error)
}

var _ cancelQueryServer = (*Server)(nil)
