// Local-only pass-through meter for the isolated SeaweedFS endpoint.
package main

import (
	"crypto/sha256"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"path"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

type counter struct {
	http.ResponseWriter
	n      int64
	status int
	failed bool
}

func (c *counter) WriteHeader(code int) {
	if code >= 200 && c.status == 0 {
		c.status = code
	}
	c.ResponseWriter.WriteHeader(code)
}

func (c *counter) Write(b []byte) (int, error) {
	n, e := c.ResponseWriter.Write(b)
	c.n += int64(n)
	c.failed = c.failed || e != nil || n != len(b)
	return n, e
}

func (c *counter) outcome(complete, canceled bool) string {
	if !complete || c.failed || canceled {
		return "_aborted"
	}
	if c.status >= 400 {
		return "_error"
	}
	return ""
}

type upload struct {
	io.ReadCloser
	bytes atomic.Int64
}

func (u *upload) Read(b []byte) (int, error) {
	n, err := u.ReadCloser.Read(b)
	u.bytes.Add(int64(n))
	return n, err
}

func main() {
	detail := os.Getenv("LH_PROFILE_DETAIL") == "1"
	addr, err := net.ResolveTCPAddr("tcp4", os.Args[1])
	if err != nil || !addr.IP.IsLoopback() {
		panic("local only")
	}
	u := &url.URL{Scheme: "http", Host: addr.String()}
	p := httputil.NewSingleHostReverseProxy(u)
	l, e := net.Listen("tcp4", "127.0.0.1:0")
	if e != nil {
		panic(e)
	}
	if e = os.WriteFile(os.Args[2], []byte(l.Addr().String()), 0600); e != nil {
		panic(e)
	}
	var boundary sync.RWMutex
	if e = http.Serve(l, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/__lh_meter_boundary" {
			boundary.Lock()
			defer boundary.Unlock()
			w.WriteHeader(http.StatusNoContent)
			return
		}
		boundary.RLock()
		defer boundary.RUnlock()
		c := &counter{ResponseWriter: w}
		var body *upload
		if detail && r.Method == "PUT" && r.Body != nil {
			body = &upload{ReadCloser: r.Body}
			r.Body = body
		}
		t := time.Now()
		complete := false
		defer func() {
			kind := "metadata"
			if strings.HasSuffix(r.URL.Path, ".parquet") {
				kind = "data"
			}
			suffix := c.outcome(complete, r.Context().Err() != nil)
			if suffix != "" {
				fmt.Fprintf(os.Stderr, "IO_ERROR epoch_ms=%d method=%s kind=%s status=%d canceled=%t write_failed=%t complete=%t elapsed_ms=%d\n", time.Now().UnixMilli(), r.Method, kind, c.status, r.Context().Err() != nil, c.failed, complete, time.Since(t).Milliseconds())
			}
			if detail && (r.Method == "GET" || body != nil) {
				size := c.n
				if body != nil {
					size = body.bytes.Load()
				}
				dir := sha256.Sum256([]byte(path.Dir(r.URL.Path)))
				fmt.Printf("%s%s %s %x:%x %d %d\n", kind, suffix, r.Method, dir, sha256.Sum256([]byte(r.URL.Path)), size, c.status)
				return
			}
			if r.Method != "GET" {
				return
			}
			fmt.Println(kind+suffix, c.n, time.Since(t).Microseconds())
		}()
		p.ServeHTTP(c, r)
		complete = true
	})); e != nil {
		panic(e)
	}
}
