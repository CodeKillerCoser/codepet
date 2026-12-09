package main

import (
	"context"
	"net"
	"net/url"
	"os"
	"os/exec"
	"slices"
	"strconv"
	"strings"
	"time"
)

// Finder-launched applications need not inherit the proxy variables of a shell.
func hubProxyEnvironment() []string {
	env := os.Environ()
	for _, key := range []string{"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"} {
		if os.Getenv(key) != "" {
			return env
		}
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	settings, err := exec.CommandContext(ctx, "/usr/sbin/scutil", "--proxy").Output()
	if err != nil {
		return env
	}
	return withProxyEnv(env, manualProxyEnv(string(settings), os.Getenv("NO_PROXY"), os.Getenv("no_proxy")))
}

func withProxyEnv(base, overrides []string) []string {
	if len(overrides) == 0 {
		return base
	}
	keys := map[string]bool{}
	for _, entry := range overrides {
		if k, _, ok := strings.Cut(entry, "="); ok {
			keys[k] = true
		}
	}
	out := make([]string, 0, len(base)+len(overrides))
	for _, entry := range base {
		if k, _, ok := strings.Cut(entry, "="); ok && keys[k] {
			continue
		}
		out = append(out, entry)
	}
	return append(out, overrides...)
}

func manualProxyEnv(settings, upperBypass, lowerBypass string) []string {
	values := map[string]string{}
	var exceptions []string
	depth := 0
	inExceptions := false
	for _, line := range strings.Split(settings, "\n") {
		line = strings.TrimSpace(line)
		if line == "}" {
			depth--
			if depth < 2 {
				inExceptions = false
			}
			continue
		}
		key, value, _ := strings.Cut(line, " : ")
		if strings.HasSuffix(line, "<dictionary> {") || strings.HasSuffix(line, "<array> {") {
			if depth == 1 {
				inExceptions = key == "ExceptionsList"
			}
			depth++
		} else if depth == 1 {
			values[key] = value
		} else if depth == 2 && inExceptions && value != "" && value != "<local>" {
			exceptions = append(exceptions, value)
		}
	}
	// A single fixed URL cannot express PAC or auto-discovery routing.
	if values["ProxyAutoConfigEnable"] == "1" || values["ProxyAutoDiscoveryEnable"] == "1" {
		return nil
	}
	var env []string
	for _, scheme := range []string{"HTTP", "HTTPS"} {
		host := values[scheme+"Proxy"]
		port, err := strconv.Atoi(values[scheme+"Port"])
		if values[scheme+"Enable"] != "1" || host == "" || err != nil || port < 1 || port > 65535 {
			continue
		}
		// Both web proxy settings describe an HTTP forward proxy.
		proxy := url.URL{Scheme: "http", Host: net.JoinHostPort(strings.Trim(host, "[]"), strconv.Itoa(port))}
		key := scheme + "_PROXY"
		env = append(env, key+"="+proxy.String(), strings.ToLower(key)+"="+proxy.String())
	}
	if len(env) == 0 {
		host := values["SOCKSProxy"]
		port, err := strconv.Atoi(values["SOCKSPort"])
		if values["SOCKSEnable"] == "1" && host != "" && err == nil && port >= 1 && port <= 65535 {
			proxy := url.URL{Scheme: "socks5", Host: net.JoinHostPort(strings.Trim(host, "[]"), strconv.Itoa(port))}
			env = append(env, "ALL_PROXY="+proxy.String(), "all_proxy="+proxy.String())
		}
	}
	if len(env) == 0 {
		return nil
	}
	exceptions = append(exceptions, "localhost", "127.0.0.1", "::1")
	var bypass []string
	for _, entry := range append(strings.Split(upperBypass+","+lowerBypass, ","), exceptions...) {
		if entry = strings.TrimSpace(entry); entry != "" && !slices.Contains(bypass, entry) {
			bypass = append(bypass, entry)
		}
	}
	list := strings.Join(bypass, ",")
	return append(env, "NO_PROXY="+list, "no_proxy="+list)
}
