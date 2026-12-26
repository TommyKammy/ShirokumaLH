package main

import (
	"fmt"
	"net"
	"net/url"
	"strconv"
	"strings"
)

// Config is the validated command-line configuration for the Flight SQL sidecar.
type Config struct {
	Listen   string
	EdgeURL  string
	PageSize int
}

const (
	defaultListen   = "127.0.0.1:28815"
	defaultPageSize = 10000
)

func parseConfig(args []string) (Config, error) {
	fs := newFlagSet()
	listen := fs.String("listen", defaultListen, "loopback address to listen on")
	edge := fs.String("edge", "", "local Native edge HTTP base URL")
	pageSize := fs.Int("page-size", defaultPageSize, "page_size sent to POST /v1/sql (0 omits it)")
	if err := fs.Parse(args); err != nil {
		return Config{}, err
	}
	if fs.NArg() != 0 {
		return Config{}, fmt.Errorf("unexpected positional arguments: %s", strings.Join(fs.Args(), " "))
	}
	cfg := Config{Listen: strings.TrimSpace(*listen), EdgeURL: strings.TrimSpace(*edge), PageSize: *pageSize}
	if err := validateListenAddr(cfg.Listen); err != nil {
		return Config{}, err
	}
	if _, err := validateEdgeURL(cfg.EdgeURL); err != nil {
		return Config{}, err
	}
	if cfg.PageSize < 0 || cfg.PageSize > 65536 {
		return Config{}, fmt.Errorf("page-size must be between 0 and 65536")
	}
	return cfg, nil
}

func validateListenAddr(addr string) error {
	if addr == "" {
		return fmt.Errorf("listen address is required")
	}
	host, portText, err := net.SplitHostPort(addr)
	if err != nil {
		return fmt.Errorf("listen address must be host:port: %w", err)
	}
	if host != "127.0.0.1" {
		return fmt.Errorf("listen host must be 127.0.0.1 (got %q)", host)
	}
	port, err := strconv.Atoi(portText)
	if err != nil || port < 1 || port > 65535 {
		return fmt.Errorf("listen port must be an integer between 1 and 65535")
	}
	return nil
}

func validateEdgeURL(raw string) (*url.URL, error) {
	if raw == "" {
		return nil, fmt.Errorf("edge URL is required")
	}
	u, err := url.Parse(raw)
	if err != nil {
		return nil, fmt.Errorf("invalid edge URL: %w", err)
	}
	if u.Scheme != "http" && u.Scheme != "https" {
		return nil, fmt.Errorf("edge URL scheme must be http or https")
	}
	if u.User != nil {
		return nil, fmt.Errorf("edge URL must not include credentials")
	}
	if u.Host == "" {
		return nil, fmt.Errorf("edge URL must include a host")
	}
	if u.RawQuery != "" || u.Fragment != "" {
		return nil, fmt.Errorf("edge URL must not include a query or fragment")
	}
	if u.Path != "" && u.Path != "/" {
		return nil, fmt.Errorf("edge URL must not include a path")
	}
	host := u.Hostname()
	if host == "" {
		return nil, fmt.Errorf("edge URL must include a host")
	}
	ip := net.ParseIP(host)
	if host != "localhost" && (ip == nil || !ip.IsLoopback()) {
		return nil, fmt.Errorf("edge URL host must be loopback (got %q)", host)
	}
	if u.Port() != "" {
		port, err := strconv.Atoi(u.Port())
		if err != nil || port < 1 || port > 65535 {
			return nil, fmt.Errorf("edge URL port must be between 1 and 65535")
		}
	}
	clean := *u
	clean.Path = ""
	clean.RawPath = ""
	return &clean, nil
}
