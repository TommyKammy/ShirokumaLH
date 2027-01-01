package main

import (
	"io"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestOutcomes(t *testing.T) {
	for _, test := range []struct {
		status                     int
		complete, canceled, failed bool
		suffix                     string
	}{
		{206, true, false, false, ""},
		{503, true, false, false, "_error"},
		{502, true, true, false, "_aborted"},
		{200, false, false, false, "_aborted"},
		{206, true, false, true, "_aborted"},
	} {
		c := &counter{ResponseWriter: httptest.NewRecorder(), failed: test.failed}
		c.WriteHeader(test.status)
		if got := c.outcome(test.complete, test.canceled); got != test.suffix {
			t.Errorf("%+v got %q", test, got)
		}
	}
}

func TestUploadBodyBytes(t *testing.T) {
	u := &upload{ReadCloser: io.NopCloser(strings.NewReader("abcdef"))}
	b := make([]byte, 2)
	if n, err := u.Read(b); n != 2 || err != nil || u.bytes.Load() != 2 {
		t.Fatal("partial read")
	}
	if _, err := io.Copy(io.Discard, u); err != nil || u.bytes.Load() != 6 {
		t.Fatal("body size")
	}
}
