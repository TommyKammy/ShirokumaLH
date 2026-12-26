package main

import (
	"context"
	"regexp"
	"sort"
	"strings"

	"github.com/apache/arrow-go/v18/arrow"
	"github.com/apache/arrow-go/v18/arrow/array"
	"github.com/apache/arrow-go/v18/arrow/flight"
	"github.com/apache/arrow-go/v18/arrow/flight/flightsql"
	"github.com/apache/arrow-go/v18/arrow/flight/flightsql/schema_ref"
	"github.com/apache/arrow-go/v18/arrow/memory"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

func (s *Server) metaRows(ctx context.Context, token, sql string) (*JSONResult, error) {
	resp, err := s.client.SQL(ctx, token, sql, 0, "")
	if err != nil {
		return nil, mapContextOrEdgeError(ctx, err)
	}
	defer resp.Close()
	if resp.JSON == nil {
		return nil, status.Error(codes.Internal, "edge returned a non-JSON metadata result")
	}
	return resp.JSON, nil
}

func batchChannel(batch arrow.RecordBatch) <-chan flight.StreamChunk {
	ch := make(chan flight.StreamChunk, 1)
	ch <- flight.StreamChunk{Data: batch}
	close(ch)
	return ch
}

func compileLike(pattern string) (*regexp.Regexp, error) {
	var b strings.Builder
	b.WriteString("^(?s:")
	runes := []rune(pattern)
	for i := 0; i < len(runes); i++ {
		switch runes[i] {
		case '\\':
			if i+1 < len(runes) {
				i++
				b.WriteString(regexp.QuoteMeta(string(runes[i])))
			} else {
				b.WriteString(regexp.QuoteMeta("\\"))
			}
		case '%':
			b.WriteString(".*")
		case '_':
			b.WriteString(".")
		default:
			b.WriteString(regexp.QuoteMeta(string(runes[i])))
		}
	}
	b.WriteString(")$")
	return regexp.Compile(b.String())
}

func matchLikeFilter(pattern *string, value string) (bool, error) {
	if pattern == nil {
		return true, nil
	}
	re, err := compileLike(*pattern)
	if err != nil {
		return false, err
	}
	return re.MatchString(value), nil
}

func quoteIdent(name string) string {
	return `"` + strings.ReplaceAll(name, `"`, `""`) + `"`
}

func qualifiedName(catalog, schema, table string) string {
	return quoteIdent(catalog) + "." + quoteIdent(schema) + "." + quoteIdent(table)
}

func (s *Server) GetFlightInfoCatalogs(_ context.Context, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	return s.flightInfoForSchema(desc, schema_ref.Catalogs), nil
}

func (s *Server) DoGetCatalogs(ctx context.Context) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	res, err := s.metaRows(ctx, token, "SHOW DATABASES")
	if err != nil {
		return nil, nil, err
	}
	idx := columnIndex(res, "name")
	if idx < 0 {
		return nil, nil, status.Error(codes.Internal, "SHOW DATABASES result is missing the name column")
	}
	seen := make(map[string]struct{})
	var names []string
	for _, row := range res.Rows {
		name := stringCell(row, idx)
		if name == "" {
			continue
		}
		if _, exists := seen[name]; exists {
			continue
		}
		seen[name] = struct{}{}
		names = append(names, name)
	}
	sort.Strings(names)
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema_ref.Catalogs)
	defer bldr.Release()
	sb := bldr.Field(0).(*array.StringBuilder)
	for _, name := range names {
		sb.Append(name)
	}
	return schema_ref.Catalogs, batchChannel(bldr.NewRecordBatch()), nil
}

func (s *Server) GetFlightInfoSchemas(_ context.Context, _ flightsql.GetDBSchemas, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	return s.flightInfoForSchema(desc, schema_ref.DBSchemas), nil
}

type schemaRecord struct {
	Catalog string
	Name    string
}

func (s *Server) DoGetDBSchemas(ctx context.Context, cmd flightsql.GetDBSchemas) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	res, err := s.metaRows(ctx, token, "SHOW SCHEMAS IN ACCOUNT")
	if err != nil {
		return nil, nil, err
	}
	catIdx := columnIndex(res, "database_name")
	nameIdx := columnIndex(res, "name")
	if catIdx < 0 || nameIdx < 0 {
		return nil, nil, status.Error(codes.Internal, "SHOW SCHEMAS result is missing database_name or name")
	}
	var recs []schemaRecord
	for _, row := range res.Rows {
		cat := stringCell(row, catIdx)
		name := stringCell(row, nameIdx)
		if cmd.GetCatalog() != nil && cat != *cmd.GetCatalog() {
			continue
		}
		ok, err := matchLikeFilter(cmd.GetDBSchemaFilterPattern(), name)
		if err != nil {
			return nil, nil, status.Errorf(codes.InvalidArgument, "invalid schema filter pattern: %v", err)
		}
		if !ok {
			continue
		}
		recs = append(recs, schemaRecord{Catalog: cat, Name: name})
	}
	sort.Slice(recs, func(i, j int) bool {
		if recs[i].Catalog != recs[j].Catalog {
			return recs[i].Catalog < recs[j].Catalog
		}
		return recs[i].Name < recs[j].Name
	})
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema_ref.DBSchemas)
	defer bldr.Release()
	catB := bldr.Field(0).(*array.StringBuilder)
	nameB := bldr.Field(1).(*array.StringBuilder)
	for _, rec := range recs {
		catB.Append(rec.Catalog)
		nameB.Append(rec.Name)
	}
	return schema_ref.DBSchemas, batchChannel(bldr.NewRecordBatch()), nil
}

func (s *Server) GetFlightInfoTables(_ context.Context, cmd flightsql.GetTables, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	if cmd.GetIncludeSchema() {
		return s.flightInfoForSchema(desc, schema_ref.TablesWithIncludedSchema), nil
	}
	return s.flightInfoForSchema(desc, schema_ref.Tables), nil
}

type tableRecord struct {
	Catalog    string
	Schema     string
	Name       string
	Type       string
	SchemaData []byte
	describe   string
}

func tableTypeFilter(types []string) (wantTables, wantViews bool) {
	if len(types) == 0 {
		return true, true
	}
	for _, t := range types {
		switch strings.ToUpper(strings.TrimSpace(t)) {
		case "TABLE", "BASE TABLE":
			wantTables = true
		case "VIEW":
			wantViews = true
		}
	}
	return wantTables, wantViews
}

func filterTableCommand(cmd flightsql.GetTables, cat, schema, name string) (bool, error) {
	if cmd.GetCatalog() != nil && cat != *cmd.GetCatalog() {
		return false, nil
	}
	ok, err := matchLikeFilter(cmd.GetDBSchemaFilterPattern(), schema)
	if err != nil || !ok {
		return false, err
	}
	ok, err = matchLikeFilter(cmd.GetTableNameFilterPattern(), name)
	if err != nil || !ok {
		return false, err
	}
	return true, nil
}

func (s *Server) collectTables(ctx context.Context, token string, cmd flightsql.GetTables) ([]tableRecord, error) {
	wantTables, wantViews := tableTypeFilter(cmd.GetTableTypes())
	var recs []tableRecord
	addFromShow := func(sql, typ, describeKind string) error {
		res, err := s.metaRows(ctx, token, sql)
		if err != nil {
			return err
		}
		nameIdx := columnIndex(res, "name")
		catIdx := columnIndex(res, "database_name")
		schemaIdx := columnIndex(res, "schema_name")
		if nameIdx < 0 || catIdx < 0 || schemaIdx < 0 {
			return status.Error(codes.Internal, "SHOW object result is missing name/database_name/schema_name")
		}
		for _, row := range res.Rows {
			name := stringCell(row, nameIdx)
			cat := stringCell(row, catIdx)
			schema := stringCell(row, schemaIdx)
			ok, err := filterTableCommand(cmd, cat, schema, name)
			if err != nil {
				return status.Errorf(codes.InvalidArgument, "invalid table metadata filter: %v", err)
			}
			if !ok {
				continue
			}
			recs = append(recs, tableRecord{
				Catalog:  cat,
				Schema:   schema,
				Name:     name,
				Type:     typ,
				describe: describeKind + " " + qualifiedName(cat, schema, name),
			})
		}
		return nil
	}
	if wantTables {
		if err := addFromShow("SHOW TABLES IN ACCOUNT", "TABLE", "DESCRIBE TABLE"); err != nil {
			return nil, err
		}
	}
	if wantViews {
		if err := addFromShow("SHOW VIEWS IN ACCOUNT", "VIEW", "DESCRIBE VIEW"); err != nil {
			return nil, err
		}
	}
	sort.Slice(recs, func(i, j int) bool {
		a, b := recs[i], recs[j]
		if a.Catalog != b.Catalog {
			return a.Catalog < b.Catalog
		}
		if a.Schema != b.Schema {
			return a.Schema < b.Schema
		}
		if a.Name != b.Name {
			return a.Name < b.Name
		}
		return a.Type < b.Type
	})
	return recs, nil
}

func (s *Server) DoGetTables(ctx context.Context, cmd flightsql.GetTables) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	recs, err := s.collectTables(ctx, token, cmd)
	if err != nil {
		return nil, nil, err
	}
	schema := schema_ref.Tables
	if cmd.GetIncludeSchema() {
		schema = schema_ref.TablesWithIncludedSchema
		for i := range recs {
			descRes, err := s.metaRows(ctx, token, recs[i].describe)
			if err != nil {
				return nil, nil, err
			}
			arrowSchema, err := schemaFromDescribe(descRes)
			if err != nil {
				return nil, nil, status.Errorf(codes.Internal, "could not build schema for %s.%s.%s: %v", recs[i].Catalog, recs[i].Schema, recs[i].Name, err)
			}
			recs[i].SchemaData = flight.SerializeSchema(arrowSchema, memory.DefaultAllocator)
		}
	}
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema)
	defer bldr.Release()
	catB := bldr.Field(0).(*array.StringBuilder)
	schemaB := bldr.Field(1).(*array.StringBuilder)
	nameB := bldr.Field(2).(*array.StringBuilder)
	typeB := bldr.Field(3).(*array.StringBuilder)
	var binB *array.BinaryBuilder
	if cmd.GetIncludeSchema() {
		binB = bldr.Field(4).(*array.BinaryBuilder)
	}
	for _, rec := range recs {
		catB.Append(rec.Catalog)
		schemaB.Append(rec.Schema)
		nameB.Append(rec.Name)
		typeB.Append(rec.Type)
		if binB != nil {
			binB.Append(rec.SchemaData)
		}
	}
	return schema, batchChannel(bldr.NewRecordBatch()), nil
}

func (s *Server) GetFlightInfoTableTypes(_ context.Context, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	return s.flightInfoForSchema(desc, schema_ref.TableTypes), nil
}

func (s *Server) DoGetTableTypes(ctx context.Context) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	if _, ok := tokenFromContext(ctx); !ok {
		return nil, nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema_ref.TableTypes)
	defer bldr.Release()
	sb := bldr.Field(0).(*array.StringBuilder)
	sb.Append("TABLE")
	sb.Append("VIEW")
	return schema_ref.TableTypes, batchChannel(bldr.NewRecordBatch()), nil
}

func (s *Server) fetchObjectRows(ctx context.Context, token string) ([]tableRecord, error) {
	var recs []tableRecord
	for _, q := range []struct {
		sql, typ, kind string
	}{
		{"SHOW TABLES IN ACCOUNT", "TABLE", "DESCRIBE TABLE"},
		{"SHOW VIEWS IN ACCOUNT", "VIEW", "DESCRIBE VIEW"},
	} {
		res, err := s.metaRows(ctx, token, q.sql)
		if err != nil {
			return nil, err
		}
		nameIdx := columnIndex(res, "name")
		catIdx := columnIndex(res, "database_name")
		schemaIdx := columnIndex(res, "schema_name")
		if nameIdx < 0 || catIdx < 0 || schemaIdx < 0 {
			return nil, status.Error(codes.Internal, "SHOW object result is missing name/database_name/schema_name")
		}
		for _, row := range res.Rows {
			cat := stringCell(row, catIdx)
			schema := stringCell(row, schemaIdx)
			name := stringCell(row, nameIdx)
			recs = append(recs, tableRecord{
				Catalog:  cat,
				Schema:   schema,
				Name:     name,
				Type:     q.typ,
				describe: q.kind + " " + qualifiedName(cat, schema, name),
			})
		}
	}
	return recs, nil
}

func matchTableRef(ref flightsql.TableRef, rec tableRecord) bool {
	if ref.Catalog != nil && rec.Catalog != *ref.Catalog {
		return false
	}
	if ref.DBSchema != nil && rec.Schema != *ref.DBSchema {
		return false
	}
	return rec.Name == ref.Table
}

func (s *Server) GetFlightInfoPrimaryKeys(_ context.Context, _ flightsql.TableRef, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	return s.flightInfoForSchema(desc, schema_ref.PrimaryKeys), nil
}

func (s *Server) DoGetPrimaryKeys(ctx context.Context, ref flightsql.TableRef) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	token, ok := tokenFromContext(ctx)
	if !ok {
		return nil, nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	recs, err := s.fetchObjectRows(ctx, token)
	if err != nil {
		return nil, nil, err
	}
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema_ref.PrimaryKeys)
	defer bldr.Release()
	catB := bldr.Field(0).(*array.StringBuilder)
	schemaB := bldr.Field(1).(*array.StringBuilder)
	tableB := bldr.Field(2).(*array.StringBuilder)
	columnB := bldr.Field(3).(*array.StringBuilder)
	seqB := bldr.Field(4).(*array.Int32Builder)
	nameB := bldr.Field(5).(*array.StringBuilder)
	for _, rec := range recs {
		if !matchTableRef(ref, rec) {
			continue
		}
		descRes, err := s.metaRows(ctx, token, rec.describe)
		if err != nil {
			return nil, nil, err
		}
		nameIdx := columnIndex(descRes, "name")
		pkIdx := columnIndex(descRes, "primary key")
		if nameIdx < 0 || pkIdx < 0 {
			continue
		}
		var seq int32 = 1
		for _, row := range descRes.Rows {
			if !strings.EqualFold(stringCell(row, pkIdx), "Y") {
				continue
			}
			catB.Append(rec.Catalog)
			schemaB.Append(rec.Schema)
			tableB.Append(rec.Name)
			columnB.Append(stringCell(row, nameIdx))
			seqB.Append(seq)
			seq++
			nameB.AppendNull()
		}
	}
	return schema_ref.PrimaryKeys, batchChannel(bldr.NewRecordBatch()), nil
}

func (s *Server) emptyKeysResult(ctx context.Context, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	if _, ok := tokenFromContext(ctx); !ok {
		return nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	return s.flightInfoForSchema(desc, schema_ref.ImportedExportedKeysAndCrossReference), nil
}

func emptyKeysChannel() (*arrow.Schema, <-chan flight.StreamChunk) {
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema_ref.ImportedExportedKeysAndCrossReference)
	defer bldr.Release()
	return schema_ref.ImportedExportedKeysAndCrossReference, batchChannel(bldr.NewRecordBatch())
}

func (s *Server) GetFlightInfoExportedKeys(ctx context.Context, _ flightsql.TableRef, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	return s.emptyKeysResult(ctx, desc)
}

func (s *Server) DoGetExportedKeys(context.Context, flightsql.TableRef) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	schema, ch := emptyKeysChannel()
	return schema, ch, nil
}

func (s *Server) GetFlightInfoImportedKeys(ctx context.Context, _ flightsql.TableRef, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	return s.emptyKeysResult(ctx, desc)
}

func (s *Server) DoGetImportedKeys(context.Context, flightsql.TableRef) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	schema, ch := emptyKeysChannel()
	return schema, ch, nil
}

func (s *Server) GetFlightInfoCrossReference(ctx context.Context, _ flightsql.CrossTableRef, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	return s.emptyKeysResult(ctx, desc)
}

func (s *Server) DoGetCrossReference(context.Context, flightsql.CrossTableRef) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	schema, ch := emptyKeysChannel()
	return schema, ch, nil
}

func (s *Server) GetFlightInfoXdbcTypeInfo(_ context.Context, _ flightsql.GetXdbcTypeInfo, desc *flight.FlightDescriptor) (*flight.FlightInfo, error) {
	return s.flightInfoForSchema(desc, schema_ref.XdbcTypeInfo), nil
}

type xdbcTypeRow struct {
	name          string
	dataType      int32
	columnSize    int32
	nullable      int32
	caseSensitive bool
	searchable    int32
	unsigned      bool
	fixedPrec     bool
	autoIncrement bool
	sqlDataType   int32
}

func (s *Server) DoGetXdbcTypeInfo(ctx context.Context, cmd flightsql.GetXdbcTypeInfo) (*arrow.Schema, <-chan flight.StreamChunk, error) {
	if _, ok := tokenFromContext(ctx); !ok {
		return nil, nil, status.Error(codes.Unauthenticated, "UNAUTHENTICATED")
	}
	types := []xdbcTypeRow{
		{"BIGINT", -5, 19, 1, false, 1, false, false, false, -5},
		{"DOUBLE", 8, 15, 1, false, 1, false, false, false, 8},
		{"DECIMAL", 3, 38, 1, false, 1, false, true, false, 3},
		{"VARCHAR", 12, 16777216, 1, true, 1, false, false, false, 12},
		{"BOOLEAN", 16, 1, 1, false, 1, false, false, false, 16},
		{"DATE", 91, 10, 1, false, 1, false, false, false, 91},
		{"TIMESTAMP", 93, 26, 1, false, 1, false, false, false, 93},
		{"BINARY", -2, 8388608, 1, false, 1, false, true, false, -2},
	}
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema_ref.XdbcTypeInfo)
	defer bldr.Release()
	appendNull := func(i int) {
		switch b := bldr.Field(i).(type) {
		case *array.StringBuilder:
			b.AppendNull()
		case *array.Int32Builder:
			b.AppendNull()
		case *array.BooleanBuilder:
			b.AppendNull()
		case *array.ListBuilder:
			b.AppendNull()
		}
	}
	for _, t := range types {
		if cmd.GetDataType() != nil && *cmd.GetDataType() != t.dataType {
			continue
		}
		bldr.Field(0).(*array.StringBuilder).Append(t.name)
		bldr.Field(1).(*array.Int32Builder).Append(t.dataType)
		bldr.Field(2).(*array.Int32Builder).Append(t.columnSize)
		appendNull(3)
		appendNull(4)
		appendNull(5)
		bldr.Field(6).(*array.Int32Builder).Append(t.nullable)
		bldr.Field(7).(*array.BooleanBuilder).Append(t.caseSensitive)
		bldr.Field(8).(*array.Int32Builder).Append(t.searchable)
		bldr.Field(9).(*array.BooleanBuilder).Append(t.unsigned)
		bldr.Field(10).(*array.BooleanBuilder).Append(t.fixedPrec)
		bldr.Field(11).(*array.BooleanBuilder).Append(t.autoIncrement)
		appendNull(12)
		appendNull(13)
		appendNull(14)
		bldr.Field(15).(*array.Int32Builder).Append(t.sqlDataType)
		appendNull(16)
		appendNull(17)
		appendNull(18)
	}
	return schema_ref.XdbcTypeInfo, batchChannel(bldr.NewRecordBatch()), nil
}
