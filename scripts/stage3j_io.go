// Local-only pass-through meter for the isolated SeaweedFS endpoint.
package main

import (
	"fmt"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"strings"
	"sync"
	"time"
)

type counter struct {
	http.ResponseWriter
	n int64
}

func (c *counter) Write(b []byte) (int, error) {
	n, e := c.ResponseWriter.Write(b)
	c.n += int64(n)
	return n, e
}
func main() {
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
		t := time.Now()
		complete := false
		if r.Method == "GET" {
			defer func() {
				kind := "metadata"
				if strings.HasSuffix(r.URL.Path, ".parquet") {
					kind = "data"
				}
				if !complete {
					kind += "_aborted"
				}
				fmt.Println(kind, c.n, time.Since(t).Microseconds())
			}()
		}
		p.ServeHTTP(c, r)
		complete = true
	})); e != nil {
		panic(e)
	}
}
