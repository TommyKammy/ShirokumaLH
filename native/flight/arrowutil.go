package main

import (
	"encoding/json"
	"fmt"
	"strconv"
	"strings"

	"github.com/apache/arrow-go/v18/arrow"
	"github.com/apache/arrow-go/v18/arrow/array"
	"github.com/apache/arrow-go/v18/arrow/memory"
)

// jsonResultToBatch converts a control-plane JSON result to an Arrow record batch
// with the same type mapping as the engine's metadata conversion.
func jsonResultToBatch(res *JSONResult) (arrow.RecordBatch, *arrow.Schema, error) {
	if res == nil {
		return nil, nil, fmt.Errorf("nil JSON result")
	}
	fields := make([]arrow.Field, len(res.Columns))
	for i, c := range res.Columns {
		var dt arrow.DataType
		switch c.Type {
		case "text":
			dt = arrow.BinaryTypes.String
		case "int":
			dt = arrow.PrimitiveTypes.Int64
		case "bool":
			dt = arrow.FixedWidthTypes.Boolean
		case "timestamp":
			dt = &arrow.TimestampType{Unit: arrow.Microsecond, TimeZone: "UTC"}
		default:
			return nil, nil, fmt.Errorf("unsupported control result column type %q", c.Type)
		}
		fields[i] = arrow.Field{Name: c.Name, Type: dt, Nullable: true}
	}
	schema := arrow.NewSchema(fields, nil)
	if len(res.Columns) == 0 && len(res.Rows) > 0 {
		return nil, nil, fmt.Errorf("control result has rows but no columns")
	}
	bldr := array.NewRecordBuilder(memory.DefaultAllocator, schema)
	defer bldr.Release()
	for rIdx, row := range res.Rows {
		if len(row) != len(res.Columns) {
			return nil, nil, fmt.Errorf("control result row %d has %d values for %d columns", rIdx, len(row), len(res.Columns))
		}
		for cIdx, c := range res.Columns {
			v := row[cIdx]
			if v == nil {
				bldr.Field(cIdx).AppendNull()
				continue
			}
			switch c.Type {
			case "text":
				s, ok := valueString(v)
				if !ok {
					return nil, nil, fmt.Errorf("control result column %q row %d is not text", c.Name, rIdx)
				}
				bldr.Field(cIdx).(*array.StringBuilder).Append(s)
			case "int":
				n, ok := parseJSONInt64(v)
				if !ok {
					return nil, nil, fmt.Errorf("control result column %q row %d is not an integer", c.Name, rIdx)
				}
				bldr.Field(cIdx).(*array.Int64Builder).Append(n)
			case "bool":
				b, ok := v.(bool)
				if !ok {
					return nil, nil, fmt.Errorf("control result column %q row %d is not a boolean", c.Name, rIdx)
				}
				bldr.Field(cIdx).(*array.BooleanBuilder).Append(b)
			case "timestamp":
				n, ok := parseJSONInt64(v)
				if !ok {
					return nil, nil, fmt.Errorf("control result column %q row %d is not a timestamp", c.Name, rIdx)
				}
				bldr.Field(cIdx).(*array.TimestampBuilder).Append(arrow.Timestamp(n))
			}
		}
	}
	batch := bldr.NewRecordBatch()
	return batch, schema, nil
}

func valueString(v any) (string, bool) {
	switch x := v.(type) {
	case string:
		return x, true
	case json.Number:
		return string(x), true
	default:
		return "", false
	}
}

func columnIndex(res *JSONResult, name string) int {
	for i, c := range res.Columns {
		if strings.EqualFold(c.Name, name) {
			return i
		}
	}
	return -1
}

func stringCell(row []any, index int) string {
	if index < 0 || index >= len(row) || row[index] == nil {
		return ""
	}
	if s, ok := row[index].(string); ok {
		return s
	}
	if n, ok := row[index].(json.Number); ok {
		return string(n)
	}
	return ""
}

func intCell(row []any, index int) (int64, bool) {
	if index < 0 || index >= len(row) {
		return 0, false
	}
	return parseJSONInt64(row[index])
}

// arrowTypeFromLogical maps Snowflake logical type names from DESCRIBE output
// to Arrow types used by table metadata responses.
func arrowTypeFromLogical(logical string) (arrow.DataType, map[string]string, error) {
	upper := strings.ToUpper(strings.TrimSpace(logical))
	base := upper
	argsText := ""
	if i := strings.IndexByte(upper, '('); i >= 0 {
		if !strings.HasSuffix(upper, ")") {
			return nil, nil, fmt.Errorf("invalid logical type %q", logical)
		}
		base = strings.TrimSpace(upper[:i])
		argsText = strings.TrimSpace(upper[i+1 : len(upper)-1])
	}
	parseArgs := func() ([]int, error) {
		if argsText == "" {
			return nil, nil
		}
		parts := strings.Split(argsText, ",")
		nums := make([]int, 0, len(parts))
		for _, p := range parts {
			p = strings.TrimSpace(p)
			if p == "" {
				continue
			}
			n, err := strconv.Atoi(p)
			if err != nil {
				return nil, fmt.Errorf("invalid logical type arguments %q", logical)
			}
			nums = append(nums, n)
		}
		return nums, nil
	}
	switch base {
	case "NUMBER", "DECIMAL", "NUMERIC", "DEC":
		nums, err := parseArgs()
		if err != nil {
			return nil, nil, err
		}
		precision, scale := 38, 0
		if len(nums) > 0 {
			precision = nums[0]
		}
		if len(nums) > 1 {
			scale = nums[1]
		}
		if len(nums) > 2 || precision < 1 || precision > 38 || scale < 0 || scale > precision {
			return nil, nil, fmt.Errorf("invalid decimal type %q", logical)
		}
		return &arrow.Decimal128Type{Precision: int32(precision), Scale: int32(scale)}, nil, nil
	case "INT", "INTEGER", "BIGINT", "SMALLINT", "TINYINT", "BYTEINT":
		return arrow.PrimitiveTypes.Int64, nil, nil
	case "FLOAT", "FLOAT4", "FLOAT8", "DOUBLE", "DOUBLE PRECISION", "REAL":
		return arrow.PrimitiveTypes.Float64, nil, nil
	case "VARCHAR", "STRING", "TEXT", "CHAR", "CHARACTER", "CHAR VARYING", "CHARACTER VARYING":
		return arrow.BinaryTypes.String, nil, nil
	case "BINARY", "VARBINARY":
		return arrow.BinaryTypes.Binary, nil, nil
	case "BOOLEAN":
		return arrow.FixedWidthTypes.Boolean, nil, nil
	case "DATE":
		return arrow.FixedWidthTypes.Date32, nil, nil
	case "TIME":
		return &arrow.Time64Type{Unit: arrow.Microsecond}, nil, nil
	case "TIMESTAMP", "TIMESTAMP_NTZ", "DATETIME":
		return &arrow.TimestampType{Unit: arrow.Microsecond}, nil, nil
	case "TIMESTAMP_LTZ", "TIMESTAMP_TZ":
		return &arrow.TimestampType{Unit: arrow.Microsecond, TimeZone: "UTC"}, nil, nil
	case "VARIANT", "OBJECT", "ARRAY":
		return arrow.BinaryTypes.String, map[string]string{"shirokuma.logical_type": base}, nil
	case "VECTOR":
		inner := strings.TrimSpace(argsText)
		before, after, ok := strings.Cut(inner, ",")
		if !ok || strings.TrimSpace(strings.ToUpper(before)) != "FLOAT" {
			return nil, nil, fmt.Errorf("invalid vector type %q", logical)
		}
		dim, err := strconv.Atoi(strings.TrimSpace(after))
		if err != nil || dim <= 0 {
			return nil, nil, fmt.Errorf("invalid vector type %q", logical)
		}
		return arrow.FixedSizeListOf(int32(dim), arrow.PrimitiveTypes.Float32), nil, nil
	default:
		return nil, nil, fmt.Errorf("unsupported logical type %q", logical)
	}
}

// schemaFromDescribe converts DESCRIBE TABLE/VIEW rows into an Arrow schema.
func schemaFromDescribe(res *JSONResult) (*arrow.Schema, error) {
	nameIdx := columnIndex(res, "name")
	typeIdx := columnIndex(res, "type")
	nullIdx := columnIndex(res, "null?")
	if nameIdx < 0 || typeIdx < 0 || nullIdx < 0 {
		return nil, fmt.Errorf("DESCRIBE result is missing name, type or null? columns")
	}
	fields := make([]arrow.Field, 0, len(res.Rows))
	for _, row := range res.Rows {
		name := stringCell(row, nameIdx)
		logical := stringCell(row, typeIdx)
		nullable := strings.EqualFold(stringCell(row, nullIdx), "Y")
		dt, meta, err := arrowTypeFromLogical(logical)
		if err != nil {
			return nil, fmt.Errorf("column %q: %w", name, err)
		}
		fields = append(fields, arrow.Field{Name: name, Type: dt, Nullable: nullable, Metadata: arrow.MetadataFrom(meta)})
	}
	return arrow.NewSchema(fields, nil), nil
}

func affectedRowsFromJSON(res *JSONResult) int64 {
	if res == nil {
		return 0
	}
	var total int64
	found := false
	for i, c := range res.Columns {
		lower := strings.ToLower(c.Name)
		if !strings.Contains(lower, "number of rows") {
			continue
		}
		found = true
		for _, row := range res.Rows {
			if n, ok := intCell(row, i); ok {
				total += n
			}
		}
	}
	if found {
		return total
	}
	return 0
}

func affectedRowsFromBatch(batch arrow.RecordBatch) int64 {
	if batch == nil {
		return 0
	}
	var total int64
	found := false
	for i := 0; i < int(batch.NumCols()); i++ {
		field := batch.Schema().Field(i)
		if !strings.Contains(strings.ToLower(field.Name), "number of rows") {
			continue
		}
		found = true
		col := batch.Column(i)
		if ints, ok := col.(*array.Int64); ok {
			for r := 0; r < ints.Len(); r++ {
				if ints.IsValid(r) {
					total += ints.Value(r)
				}
			}
		}
	}
	if found {
		return total
	}
	return 0
}
