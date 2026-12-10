package main

import (
	"slices"
	"strings"
	"testing"
)

const manualConfig = `<dictionary> {
  ExceptionsList : <array> {
    0 : *.internal
    1 : 10.0.0.0/8
  }
  HTTPEnable : 1
  HTTPProxy : 127.0.0.1
  HTTPPort : 8444
  HTTPSEnable : 1
  HTTPSProxy : ::1
  HTTPSPort : 8445
  __SCOPED__ : <dictionary> {
    en1 : <dictionary> {
      HTTPSPort : 9999
    }
  }
}`

func TestManualProxyEnv(t *testing.T) {
	want := []string{"HTTP_PROXY=http://127.0.0.1:8444", "http_proxy=http://127.0.0.1:8444",
		"HTTPS_PROXY=http://[::1]:8445", "https_proxy=http://[::1]:8445",
		"NO_PROXY=corp,*.internal,10.0.0.0/8,localhost,127.0.0.1,::1",
		"no_proxy=corp,*.internal,10.0.0.0/8,localhost,127.0.0.1,::1"}
	if got := manualProxyEnv(manualConfig, "corp", "corp,*.internal"); !slices.Equal(got, want) {
		t.Fatalf("proxy environment: %v", got)
	}
	for _, key := range []string{"ProxyAutoConfigEnable", "ProxyAutoDiscoveryEnable"} {
		settings := strings.Replace(manualConfig, "  HTTPEnable", "  "+key+" : 1\n  HTTPEnable", 1)
		if env := manualProxyEnv(settings, "", ""); len(env) != 0 {
			t.Errorf("unexpected manual overrides for %s: %v", key, env)
		}
	}
	settings := strings.NewReplacer("HTTPSPort : 8445", "HTTPSPort : 99999", "HTTPEnable : 1", "HTTPEnable : 0").Replace(manualConfig)
	if env := manualProxyEnv(settings, "", ""); len(env) != 0 {
		t.Errorf("disabled or invalid proxy was used: %v", env)
	}
	socksOnly := `<dictionary> {
  HTTPEnable : 0
  HTTPSEnable : 0
  SOCKSEnable : 1
  SOCKSProxy : 127.0.0.1
  SOCKSPort : 7897
}`
	wantSocks := []string{"ALL_PROXY=socks5://127.0.0.1:7897", "all_proxy=socks5://127.0.0.1:7897",
		"NO_PROXY=localhost,127.0.0.1,::1", "no_proxy=localhost,127.0.0.1,::1"}
	if got := manualProxyEnv(socksOnly, "", ""); !slices.Equal(got, wantSocks) {
		t.Fatalf("socks-only proxy environment: %v", got)
	}
	merged := withProxyEnv([]string{"PATH=/usr/bin", "NO_PROXY=localhost", "no_proxy=localhost"}, wantSocks)
	if slices.Contains(merged, "NO_PROXY=localhost") || slices.Contains(merged, "no_proxy=localhost") {
		t.Fatalf("duplicate NO_PROXY remained after merge: %v", merged)
	}
	if !slices.Contains(merged, "PATH=/usr/bin") || !slices.Contains(merged, "NO_PROXY=localhost,127.0.0.1,::1") {
		t.Fatalf("unexpected merged env: %v", merged)
	}
}

func TestHubKeepsExplicitProxy(t *testing.T) {
	for _, key := range []string{"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"} {
		t.Setenv(key, "")
	}
	t.Setenv("https_proxy", "http://test.invalid:3128")
	env := hubProxyEnvironment()
	if !slices.Contains(env, "https_proxy=http://test.invalid:3128") || !slices.Contains(env, "HTTPS_PROXY=") {
		t.Fatal("explicit proxy environment was replaced")
	}
}

func TestMergeLoginPath(t *testing.T) {
	got := mergeLoginPath("/usr/bin:/bin", "/opt/homebrew/bin:/usr/bin:/Users/test/go/bin", []string{"/opt/homebrew/bin", "/usr/local/bin"})
	want := "/opt/homebrew/bin:/usr/bin:/Users/test/go/bin:/bin:/usr/local/bin"
	if got != want {
		t.Fatalf("mergeLoginPath = %q, want %q", got, want)
	}
}
