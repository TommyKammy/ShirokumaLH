package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"regexp"
	"testing"

	"github.com/apache/arrow-go/v18/arrow"
	"github.com/apache/arrow-go/v18/arrow/array"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

var lowerUUIDv4RE = regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$`)

func TestLowerUUIDv4AndMatchActiveQuery(t *testing.T) {
	seen := make(map[string]struct{})
	for i := 0; i < 32; i++ {
		id, err := newLowerUUIDv4()
		if err != nil {
			t.Fatal(err)
		}
		if !lowerUUIDv4RE.MatchString(id) {
			t.Fatalf("not lowercase UUIDv4: %q", id)
		}
		if _, dup := seen[id]; dup {
			t.Fatalf("duplicate UUIDv4: %q", id)
		}
		seen[id] = struct{}{}
	}
	queries := []ActiveQuery{
		{QueryID: "11111111-1111-4111-8111-111111111111", ClientRequestID: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"},
		{QueryID: "22222222-2222-4222-8222-222222222222", ClientRequestID: "bbbbbbbb-bbbb-4bbb-bbbb-bbbbbbbbbbbb"},
	}
	if id, match := matchActiveQuery(queries, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"); match != activeUniqueMatch || id != queries[0].QueryID {
		t.Fatalf("unique match failed: %q %v", id, match)
	}
	if _, match := matchActiveQuery(queries, "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA"); match != activeNoMatch {
		t.Fatalf("client_request_id must match exactly: %v", match)
	}
	if _, match := matchActiveQuery(queries, "cccccccc-cccc-4ccc-8ccc-cccccccccccc"); match != activeNoMatch {
		t.Fatalf("missing match should not match: %v", match)
	}
	if _, match := matchActiveQuery(queries, ""); match != activeNoMatch {
		t.Fatalf("empty client_request_id must not match: %v", match)
	}
	oldServer := []ActiveQuery{{QueryID: queries[0].QueryID}}
	if _, match := matchActiveQuery(oldServer, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"); match != activeNoMatch {
		t.Fatalf("active query without client_request_id must not match: %v", match)
	}
	ambiguous := append([]ActiveQuery(nil), queries...)
	ambiguous = append(ambiguous, ActiveQuery{QueryID: "33333333-3333-4333-8333-333333333333", ClientRequestID: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"})
	if _, match := matchActiveQuery(ambiguous, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"); match != activeAmbiguousMatch {
		t.Fatalf("ambiguous match not detected: %v", match)
	}
}

func TestParseConfigValidation(t *testing.T) {
	good, err := parseConfig([]string{"-listen", "127.0.0.1:28815", "-edge", "http://127.0.0.1:8787"})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if good.Listen != "127.0.0.1:28815" || good.EdgeURL != "http://127.0.0.1:8787" || good.PageSize != defaultPageSize {
		t.Fatalf("unexpected config: %+v", good)
	}
	zeroPage, err := parseConfig([]string{"-listen", "127.0.0.1:28815", "-edge", "http://localhost:8787", "-page-size", "0"})
	if err != nil || zeroPage.PageSize != 0 {
		t.Fatalf("page-size 0 should be accepted: %+v %v", zeroPage, err)
	}
	bad := [][]string{
		{"-listen", "0.0.0.0:28815", "-edge", "http://127.0.0.1:8787"},
		{"-listen", "localhost:28815", "-edge", "http://127.0.0.1:8787"},
		{"-listen", "[::1]:28815", "-edge", "http://127.0.0.1:8787"},
		{"-listen", "127.0.0.1:0", "-edge", "http://127.0.0.1:8787"},
		{"-listen", "127.0.0.1:28815", "-edge", ""},
		{"-listen", "127.0.0.1:28815", "-edge", "ftp://127.0.0.1:8787"},
		{"-listen", "127.0.0.1:28815", "-edge", "http://example.com:8787"},
		{"-listen", "127.0.0.1:28815", "-edge", "http://user:pass@127.0.0.1:8787"},
		{"-listen", "127.0.0.1:28815", "-edge", "http://127.0.0.1:8787/path"},
		{"-listen", "127.0.0.1:28815", "-edge", "http://127.0.0.1:8787?x=1"},
		{"-listen", "127.0.0.1:28815", "-edge", "http://127.0.0.1:8787", "-page-size", "-1"},
		{"-listen", "127.0.0.1:28815", "-edge", "http://127.0.0.1:8787", "-page-size", "65537"},
		{"-listen", "127.0.0.1:28815", "-edge", "http://127.0.0.1:8787", "extra"},
	}
	for _, args := range bad {
		if _, err := parseConfig(args); err == nil {
			t.Errorf("expected parseConfig(%v) to fail", args)
		}
	}
}

func TestValidatePageLink(t *testing.T) {
	valid := "/v1/query-results/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/11111111-1111-4111-8111-111111111111/pages/12"
	got, err := validatePageLink(valid)
	if err != nil || got != valid {
		t.Fatalf("valid link rejected: %q %v", got, err)
	}
	bad := []string{
		"",
		"http://127.0.0.1:8787/v1/query-results/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/11111111-1111-4111-8111-111111111111/pages/0",
		"//evil.example/v1/query-results/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/11111111-1111-4111-8111-111111111111/pages/0",
		"/v1/sql",
		"/v1/query-results/short/11111111-1111-4111-8111-111111111111/pages/0",
		"/v1/query-results/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/11111111-1111-4111-8111-111111111111/pages/00",
		"/v1/query-results/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/11111111-1111-4111-8111-111111111111/pages/0?x=1",
	}
	for _, link := range bad {
		if _, err := validatePageLink(link); err == nil {
			t.Errorf("expected page link %q to be rejected", link)
		}
	}
}

func TestEdgeErrorMappingAndMessage(t *testing.T) {
	body := []byte(`{"code":"INSUFFICIENT_PRIVILEGES","sqlstate":"42501","message":"no access","query_id":"11111111-1111-4111-8111-111111111111"}`)
	edgeErr := structuredEdgeError(http.StatusForbidden, body, "22222222-2222-4222-8222-222222222222")
	if edgeErr.Code != "INSUFFICIENT_PRIVILEGES" || edgeErr.SQLState != "42501" || edgeErr.QueryID != "11111111-1111-4111-8111-111111111111" {
		t.Fatalf("unexpected parsed error: %+v", edgeErr)
	}
	msg := edgeErr.Error()
	for _, want := range []string{"INSUFFICIENT_PRIVILEGES", "42501", "no access", "11111111-1111-4111-8111-111111111111"} {
		if !bytes.Contains([]byte(msg), []byte(want)) {
			t.Fatalf("message %q missing %q", msg, want)
		}
	}
	if grpcCodeForEdge(edgeErr) != codes.PermissionDenied {
		t.Fatalf("wrong grpc code: %v", grpcCodeForEdge(edgeErr))
	}
	cases := []struct {
		code   string
		status int
		want   codes.Code
	}{
		{"PAT_REVOKED", 401, codes.Unauthenticated},
		{"PAT_EXPIRED", 401, codes.Unauthenticated},
		{"INVALID_TOKEN", 401, codes.Unauthenticated},
		{"OBJECT_NOT_FOUND", 404, codes.NotFound},
		{"SYNTAX_ERROR", 400, codes.InvalidArgument},
		{"QUERY_CANCELLED", 499, codes.Canceled},
		{"FEATURE_NOT_SUPPORTED", 501, codes.Unimplemented},
		{"AUTHORIZATION_UNAVAILABLE", 503, codes.Unavailable},
		{"STATEMENT_TIMEOUT", 504, codes.DeadlineExceeded},
		{"RESOURCE_LIMIT_EXCEEDED", 429, codes.ResourceExhausted},
		{"", 400, codes.InvalidArgument},
		{"", 401, codes.Unauthenticated},
		{"", 403, codes.PermissionDenied},
		{"", 404, codes.NotFound},
		{"", 409, codes.Aborted},
		{"", 429, codes.ResourceExhausted},
		{"", 499, codes.Canceled},
		{"", 500, codes.Internal},
		{"", 501, codes.Unimplemented},
		{"", 503, codes.Unavailable},
		{"", 504, codes.DeadlineExceeded},
	}
	for _, tc := range cases {
		e := &EdgeError{HTTPStatus: tc.status, Code: tc.code}
		if got := grpcCodeForEdge(e); got != tc.want {
			t.Errorf("code=%q status=%d: got %v want %v", tc.code, tc.status, got, tc.want)
		}
	}
	plain := structuredEdgeError(http.StatusUnauthorized, []byte(`{"error":"invalid_token"}`), "")
	if plain.Code != "INVALID_TOKEN" || plain.Message != "invalid_token" {
		t.Fatalf("unexpected plain error: %+v", plain)
	}
	html := structuredEdgeError(http.StatusBadGateway, []byte("<html>bad</html>"), "")
	if html.Code != "" || html.Message != "edge returned HTTP 502" {
		t.Fatalf("unexpected non-json error: %+v", html)
	}
	grpcErr := edgeErr.GRPCError()
	st, ok := status.FromError(grpcErr)
	if !ok || st.Code() != codes.PermissionDenied || !bytes.Contains([]byte(st.Message()), []byte("42501")) {
		t.Fatalf("unexpected grpc error: %v", grpcErr)
	}
	if !errors.Is(fmt.Errorf("wrapped: %w", context.Canceled), context.Canceled) {
		t.Fatal("sanity check failed")
	}
}

func TestJSONResultToBatch(t *testing.T) {
	dec := json.NewDecoder(bytes.NewBufferString(`{"columns":[
		{"name":"T","type":"text"},
		{"name":"I","type":"int"},
		{"name":"B","type":"bool"},
		{"name":"TS","type":"timestamp"}],
		"rows":[["hello",42,true,1700000000000000],[null,"9007199254740993",null,null]]}`))
	dec.UseNumber()
	var parsed JSONResult
	if err := dec.Decode(&parsed); err != nil {
		t.Fatal(err)
	}
	batch, schema, err := jsonResultToBatch(&parsed)
	if err != nil {
		t.Fatal(err)
	}
	defer batch.Release()
	if batch.NumRows() != 2 || int(batch.NumCols()) != 4 {
		t.Fatalf("unexpected shape %d x %d", batch.NumRows(), batch.NumCols())
	}
	if schema.Field(0).Type.ID() != arrow.STRING || schema.Field(1).Type.ID() != arrow.INT64 ||
		schema.Field(2).Type.ID() != arrow.BOOL || schema.Field(3).Type.ID() != arrow.TIMESTAMP {
		t.Fatalf("unexpected schema: %s", schema)
	}
	if !schema.Field(0).Nullable || !schema.Field(1).Nullable || !schema.Field(2).Nullable || !schema.Field(3).Nullable {
		t.Fatal("control result fields must be nullable")
	}
	tsType := schema.Field(3).Type.(*arrow.TimestampType)
	if tsType.Unit != arrow.Microsecond || tsType.TimeZone != "UTC" {
		t.Fatalf("unexpected timestamp type: %v", tsType)
	}
	strs := batch.Column(0).(*array.String)
	if strs.Value(0) != "hello" || strs.IsValid(1) {
		t.Fatalf("unexpected text values")
	}
	ints := batch.Column(1).(*array.Int64)
	if ints.Value(0) != 42 || ints.Value(1) != 9007199254740993 {
		t.Fatalf("unexpected int values: %v %v", ints.Value(0), ints.Value(1))
	}
	bools := batch.Column(2).(*array.Boolean)
	if !bools.Value(0) || bools.IsValid(1) {
		t.Fatalf("unexpected bool values")
	}
	ts := batch.Column(3).(*array.Timestamp)
	if ts.Value(0) != arrow.Timestamp(1700000000000000) || ts.IsValid(1) {
		t.Fatalf("unexpected timestamp values")
	}

	bad := &JSONResult{Columns: []JSONColumn{{Name: "I", Type: "int"}}, Rows: [][]any{{"not-an-int"}}}
	if _, _, err := jsonResultToBatch(bad); err == nil {
		t.Fatal("expected invalid int conversion error")
	}
	badType := &JSONResult{Columns: []JSONColumn{{Name: "X", Type: "uuid"}}}
	if _, _, err := jsonResultToBatch(badType); err == nil {
		t.Fatal("expected unsupported type error")
	}
}

func TestSchemaFromDescribe(t *testing.T) {
	res := &JSONResult{
		Columns: []JSONColumn{
			{Name: "name", Type: "text"},
			{Name: "type", Type: "text"},
			{Name: "null?", Type: "text"},
		},
		Rows: [][]any{
			{"ID", "NUMBER", "N"},
			{"AMOUNT", "NUMBER(10,2)", "Y"},
			{"CREATED", "TIMESTAMP_TZ", "Y"},
			{"TS", "TIMESTAMP_NTZ", "Y"},
			{"DAY", "DATE", "Y"},
			{"PAYLOAD", "VARIANT", "Y"},
			{"VEC", "VECTOR(FLOAT,3)", "Y"},
		},
	}
	schema, err := schemaFromDescribe(res)
	if err != nil {
		t.Fatal(err)
	}
	idDecimal, ok := schema.Field(0).Type.(*arrow.Decimal128Type)
	if !ok || idDecimal.Precision != 38 || idDecimal.Scale != 0 || schema.Field(0).Nullable {
		t.Fatalf("ID field unexpected: %v", schema.Field(0))
	}
	amountDecimal, ok := schema.Field(1).Type.(*arrow.Decimal128Type)
	if !ok || amountDecimal.Precision != 10 || amountDecimal.Scale != 2 {
		t.Fatalf("AMOUNT field unexpected: %v", schema.Field(1))
	}
	if ts := schema.Field(2).Type.(*arrow.TimestampType); ts.TimeZone != "UTC" || ts.Unit != arrow.Microsecond {
		t.Fatalf("CREATED field unexpected: %v", ts)
	}
	if ts := schema.Field(3).Type.(*arrow.TimestampType); ts.TimeZone != "" {
		t.Fatalf("TS field unexpected: %v", ts)
	}
	if schema.Field(4).Type.ID() != arrow.DATE32 {
		t.Fatalf("DAY field unexpected: %v", schema.Field(4))
	}
	metaValue, _ := schema.Field(5).Metadata.GetValue("shirokuma.logical_type")
	if schema.Field(5).Type.ID() != arrow.STRING || metaValue != "VARIANT" {
		t.Fatalf("PAYLOAD field unexpected: %v", schema.Field(5))
	}
	if _, ok := schema.Field(6).Type.(*arrow.FixedSizeListType); !ok {
		t.Fatalf("VEC field unexpected: %v", schema.Field(6).Type)
	}
	if _, _, err := arrowTypeFromLogical("TIME_TZ"); err == nil {
		t.Fatal("expected unsupported logical type error")
	}
}

func TestCompileLikeAndQuote(t *testing.T) {
	patterns := []struct {
		pat  string
		val  string
		want bool
	}{
		{"%", "ORDERS", true},
		{"ORD%", "ORDERS", true},
		{"ord%", "ORDERS", false},
		{"_RDERS", "ORDERS", true},
		{"A\\%B", "A%B", true},
		{"A\\%B", "AxB", false},
	}
	for _, tc := range patterns {
		re, err := compileLike(tc.pat)
		if err != nil {
			t.Fatal(err)
		}
		if got := re.MatchString(tc.val); got != tc.want {
			t.Errorf("pattern %q value %q: got %v want %v", tc.pat, tc.val, got, tc.want)
		}
	}
	if got := qualifiedName("A", "B\"C", "D"); got != `"A"."B""C"."D"` {
		t.Fatalf("unexpected qualified name %q", got)
	}
}
