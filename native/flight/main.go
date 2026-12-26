package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"os/signal"
	"syscall"
	"time"
)

func run(args []string, stderr io.Writer) int {
	cfg, err := parseConfig(args)
	if err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		fmt.Fprintf(stderr, "shirokuma-flight: %v\n", err)
		return 2
	}
	srv, err := NewServer(cfg.EdgeURL, Options{PageSize: cfg.PageSize})
	if err != nil {
		fmt.Fprintf(stderr, "shirokuma-flight: %v\n", err)
		return 2
	}
	defer srv.Close()

	ln, err := net.Listen("tcp4", cfg.Listen)
	if err != nil {
		fmt.Fprintf(stderr, "shirokuma-flight: listen %s: %v\n", cfg.Listen, err)
		return 1
	}
	defer ln.Close()
	addr, ok := ln.Addr().(*net.TCPAddr)
	if !ok || !addr.IP.IsLoopback() || addr.IP.String() != "127.0.0.1" {
		fmt.Fprintf(stderr, "shirokuma-flight: listener is not bound to 127.0.0.1\n")
		return 1
	}
	gs := srv.GRPCServer()
	serveErr := make(chan error, 1)
	go func() {
		serveErr <- gs.Serve(ln)
	}()
	fmt.Fprintf(stderr, "shirokuma-flight: listening on %s\n", ln.Addr())

	sigCtx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()
	select {
	case <-sigCtx.Done():
		done := make(chan struct{})
		go func() {
			gs.GracefulStop()
			close(done)
		}()
		select {
		case <-done:
		case <-time.After(5 * time.Second):
			gs.Stop()
		}
		return 0
	case err := <-serveErr:
		if err != nil && !errors.Is(err, net.ErrClosed) {
			fmt.Fprintf(stderr, "shirokuma-flight: serve: %v\n", err)
			return 1
		}
		return 0
	}
}

func main() {
	os.Exit(run(os.Args[1:], os.Stderr))
}
