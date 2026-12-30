package main

import (
	"net/http/httptest"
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
