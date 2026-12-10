package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const servicePath = "/exa.language_server_pb.LanguageServerService/"
const maxHubReply = 64 << 20

const (
	appDataDirIDE = "antigravity"
	appDataDirCLI = "antigravity-cli"
)

type diskFileStamp struct {
	mod, size, walMod, walSize int64
}

type hubClient struct {
	cmd                                                      *exec.Cmd
	owned                                                    bool
	pid                                                      int
	executable, generation, version, appDataDir, base, token string
	http                                                     *http.Client
	ctx                                                      context.Context
	stop                                                     context.CancelFunc
	exited                                                   chan struct{}
	closedBySelf                                             atomic.Bool
	modelsMu                                                 sync.RWMutex
	models                                                   map[string]object
	summaryMu                                                sync.Mutex
	summaryCache                                             map[string]nativeConversation
	ignoredSummaries                                         map[string]bool
	summaryReady                                             chan struct{}
	summaryErr                                               error
	diskProbeMu                                              sync.Mutex
	diskProbed                                               map[string]diskFileStamp
}

type hubDiscovery struct {
	PID       int    `json:"pid"`
	HTTPPort  int    `json:"httpPort"`
	HTTPSPort int    `json:"httpsPort"`
	LSVersion string `json:"lsVersion"`
	CSRFToken string `json:"csrfToken"`
	modTime   time.Time
	isIDE     bool
}

func appDataDaemonDir(appDataDir string) string {
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return ""
	}
	if appDataDir == "" {
		appDataDir = appDataDirIDE
	}
	return filepath.Join(home, ".gemini", appDataDir, "daemon")
}

func isIDEHubCommand(cmd string) bool {
	return strings.Contains(cmd, "Antigravity.app") || strings.Contains(cmd, "language_server")
}

func probeExternalHub(candidate *hubDiscovery) bool {
	base := "http://127.0.0.1:" + strconv.Itoa(candidate.HTTPPort)
	client := &http.Client{
		Timeout: 2 * time.Second,
		CheckRedirect: func(*http.Request, []*http.Request) error {
			return http.ErrUseLastResponse
		},
	}
	defer client.CloseIdleConnections()
	resp, err := client.Get(base + "/healthz")
	if err != nil {
		return false
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return false
	}
	req, err := http.NewRequest(
		http.MethodPost,
		base+servicePath+"ListProjects",
		bytes.NewReader([]byte(`{"backend":"BACKEND_TYPE_LOCAL"}`)),
	)
	if err != nil {
		return false
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Connect-Protocol-Version", "1")
	req.Header.Set("X-Codeium-Csrf-Token", candidate.CSRFToken)
	rpcResp, err := client.Do(req)
	if err != nil {
		return false
	}
	_, _ = io.Copy(io.Discard, io.LimitReader(rpcResp.Body, 4096))
	rpcResp.Body.Close()
	return rpcResp.StatusCode == http.StatusOK
}

// discoverExternalHub inspects ~/.gemini/<appDataDir>/daemon/hub_*.json for an
// already-running Antigravity language_server or Hub backend so Code Pet shares
// the single live Hub instead of spawning a competing process on the same DB.
func discoverExternalHub(appDataDir string, excludePID int) *hubDiscovery {
	dir := appDataDaemonDir(appDataDir)
	if dir == "" {
		return nil
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil
	}
	var candidates []hubDiscovery
	for _, entry := range entries {
		if entry.IsDir() {
			continue
		}
		name := entry.Name()
		if !strings.HasPrefix(name, "hub_") || !strings.HasSuffix(name, ".json") {
			continue
		}
		raw, err := os.ReadFile(filepath.Join(dir, name))
		if err != nil {
			continue
		}
		var d hubDiscovery
		if json.Unmarshal(raw, &d) != nil {
			continue
		}
		if d.PID <= 0 || d.PID == excludePID || d.HTTPPort <= 0 || d.CSRFToken == "" {
			continue
		}
		if !processAlive(d.PID) {
			continue
		}
		if info, err := entry.Info(); err == nil {
			d.modTime = info.ModTime()
		}
		d.isIDE = isIDEHubCommand(processCommand(d.PID))
		candidates = append(candidates, d)
	}
	if len(candidates) == 0 {
		return nil
	}
	// Prefer Antigravity.app's language_server over standalone CLI/Hub daemons,
	// then most recently written discovery file.
	sort.Slice(candidates, func(i, j int) bool {
		if candidates[i].isIDE != candidates[j].isIDE {
			return candidates[i].isIDE
		}
		if !candidates[i].modTime.Equal(candidates[j].modTime) {
			return candidates[i].modTime.After(candidates[j].modTime)
		}
		return candidates[i].PID > candidates[j].PID
	})
	for i := range candidates {
		if probeExternalHub(&candidates[i]) {
			found := candidates[i]
			return &found
		}
	}
	return nil
}

func attachHub(candidate *hubDiscovery, executable, appDataDir string, onClosed func(*hubClient)) *hubClient {
	if appDataDir == "" {
		appDataDir = appDataDirIDE
	}
	lifetime, stop := context.WithCancel(context.Background())
	version := strings.TrimSpace(candidate.LSVersion)
	if version == "" {
		version = "external"
	}
	h := &hubClient{
		owned:            false,
		pid:              candidate.PID,
		executable:       executable,
		version:          version,
		appDataDir:       appDataDir,
		base:             "http://127.0.0.1:" + strconv.Itoa(candidate.HTTPPort),
		token:            candidate.CSRFToken,
		ctx:              lifetime,
		stop:             stop,
		exited:           make(chan struct{}),
		generation:       newID(),
		models:           map[string]object{},
		ignoredSummaries: map[string]bool{},
		summaryReady:     make(chan struct{}),
		diskProbed:       map[string]diskFileStamp{},
		http: &http.Client{
			Transport: &http.Transport{MaxIdleConnsPerHost: 16},
			CheckRedirect: func(*http.Request, []*http.Request) error {
				return http.ErrUseLastResponse
			},
		},
	}
	go h.watchSummaries()
	go func() {
		defer func() {
			stop()
			h.http.CloseIdleConnections()
			close(h.exited)
			if !h.closedBySelf.Load() && onClosed != nil {
				onClosed(h)
			}
		}()
		ticker := time.NewTicker(2 * time.Second)
		defer ticker.Stop()
		consecutiveFailures := 0
		for {
			select {
			case <-h.ctx.Done():
				return
			case <-ticker.C:
				if !processAlive(h.pid) {
					return
				}
				probeCtx, cancel := context.WithTimeout(h.ctx, 2*time.Second)
				req, err := http.NewRequestWithContext(probeCtx, http.MethodGet, h.base+"/healthz", nil)
				var ok bool
				if err == nil {
					if resp, err := h.http.Do(req); err == nil {
						ok = resp.StatusCode == http.StatusOK
						resp.Body.Close()
					}
				}
				cancel()
				if ok {
					consecutiveFailures = 0
				} else {
					consecutiveFailures++
					if consecutiveFailures >= 3 {
						return
					}
				}
			}
		}
	}()
	return h
}

func acquireHub(executable, appDataDir string, onClosed func(*hubClient)) (*hubClient, error) {
	if appDataDir == "" {
		appDataDir = appDataDirIDE
	}
	if external := discoverExternalHub(appDataDir, 0); external != nil {
		return attachHub(external, executable, appDataDir, onClosed), nil
	}
	return launchHub(executable, appDataDir, onClosed)
}

func launchHub(executable, appDataDir string, onClosed func(*hubClient)) (*hubClient, error) {
	if appDataDir == "" {
		appDataDir = appDataDirIDE
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	version, err := exec.CommandContext(ctx, executable, "--version").Output()
	cancel()
	if err != nil {
		return nil, fmt.Errorf("agy --version: %w", err)
	}
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	port := strconv.Itoa(listener.Addr().(*net.TCPAddr).Port)
	if err = listener.Close(); err != nil {
		return nil, err
	}
	lifetime, stop := context.WithCancel(context.Background())
	h := &hubClient{owned: true, executable: executable, version: strings.TrimSpace(string(version)), appDataDir: appDataDir, base: "http://127.0.0.1:" + port, token: newID() + newID(), ctx: lifetime, stop: stop, exited: make(chan struct{}), generation: newID(), models: map[string]object{}, ignoredSummaries: map[string]bool{}, summaryReady: make(chan struct{}), diskProbed: map[string]diskFileStamp{},
		http: &http.Client{Transport: &http.Transport{MaxIdleConnsPerHost: 16}, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}}
	h.cmd = exec.Command(executable, "--hub", "--hub-port="+port, "--app_data_dir="+appDataDir)
	h.cmd.Env = append(hubProcessEnvironment(), "AGY_ENABLE_HUB=1", "AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP=1", "ANTIGRAVITY_SERVER_CSRF_TOKEN="+h.token)
	prepareProcess(h.cmd)
	if err = h.cmd.Start(); err != nil {
		stop()
		return nil, err
	}
	h.pid = h.cmd.Process.Pid
	go func() {
		_ = h.cmd.Wait()
		stop()
		h.http.CloseIdleConnections()
		close(h.exited)
		if !h.closedBySelf.Load() && onClosed != nil {
			onClosed(h)
		}
	}()
	start, finish := context.WithTimeout(h.ctx, 30*time.Second)
	defer finish()
	for start.Err() == nil {
		req, _ := http.NewRequestWithContext(start, "GET", h.base+"/healthz", nil)
		if r, e := h.http.Do(req); e == nil {
			r.Body.Close()
			if r.StatusCode == 200 {
				go h.watchSummaries()
				return h, nil
			}
		}
		select {
		case <-start.Done():
		case <-time.After(100 * time.Millisecond):
		}
	}
	h.close()
	return nil, fmt.Errorf("Hub startup failed: %w", start.Err())
}
func (h *hubClient) close() {
	select {
	case <-h.exited:
		return
	default:
	}
	h.closedBySelf.Store(true)
	h.stop()
	if !h.owned || h.cmd == nil {
		h.http.CloseIdleConnections()
		<-h.exited
		return
	}
	terminateProcess(h.cmd)
	select {
	case <-h.exited:
		return
	case <-time.After(3 * time.Second):
	}
	killProcess(h.cmd)
	<-h.exited
}
func (h *hubClient) request(ctx context.Context, method, kind string, body []byte) (*http.Response, error) {
	req, e := http.NewRequestWithContext(ctx, "POST", h.base+servicePath+method, bytes.NewReader(body))
	if e != nil {
		return nil, e
	}
	req.Header.Set("Content-Type", kind)
	req.Header.Set("Connect-Protocol-Version", "1")
	req.Header.Set("X-Codeium-Csrf-Token", h.token)
	r, e := h.http.Do(req)
	if e != nil {
		return nil, fmt.Errorf("%s: %w", method, e)
	}
	if r.StatusCode != http.StatusOK {
		defer r.Body.Close()
		var native struct{ Code, Message string }
		_ = json.NewDecoder(io.LimitReader(r.Body, 65536)).Decode(&native)
		if native.Message == "" {
			native.Message = r.Status
		}
		return nil, protocolError("hub_"+native.Code, method+": "+native.Message)
	}
	return r, nil
}
func (h *hubClient) call(ctx context.Context, method string, args object) (object, error) {
	b, e := json.Marshal(args)
	if e != nil {
		return nil, e
	}
	r, e := h.request(ctx, method, "application/json", b)
	if e != nil {
		return nil, e
	}
	defer r.Body.Close()
	b, e = io.ReadAll(io.LimitReader(r.Body, maxHubReply+1))
	if e != nil {
		return nil, e
	}
	if len(b) > maxHubReply {
		return nil, errors.New("Hub reply exceeds size limit")
	}
	var result object
	if e = json.Unmarshal(b, &result); e != nil {
		return nil, fmt.Errorf("%s: %w", method, e)
	}
	return result, nil
}
func (h *hubClient) short(method string, args object) (object, error) {
	ctx, cancel := context.WithTimeout(h.ctx, 25*time.Second)
	defer cancel()
	return h.call(ctx, method, args)
}
func (h *hubClient) subscribe(ctx context.Context, method string, args object, receive func(object)) error {
	body, _ := json.Marshal(args)
	frame := make([]byte, 5, len(body)+5)
	binary.BigEndian.PutUint32(frame[1:], uint32(len(body)))
	frame = append(frame, body...)
	r, e := h.request(ctx, method, "application/connect+json", frame)
	if e != nil {
		return e
	}
	defer r.Body.Close()
	for {
		var head [5]byte
		if _, e = io.ReadFull(r.Body, head[:]); e != nil {
			return e
		}
		n := binary.BigEndian.Uint32(head[1:])
		if n > maxHubReply {
			return errors.New("Hub stream frame exceeds limit")
		}
		payload := make([]byte, n)
		if _, e = io.ReadFull(r.Body, payload); e != nil {
			return e
		}
		var msg object
		if e = json.Unmarshal(payload, &msg); e != nil {
			return e
		}
		switch head[0] {
		case 0:
			receive(msg)
		case 2:
			if end := obj(msg["error"]); len(end) > 0 {
				return errors.New(str(end["message"]))
			}
			return nil
		default:
			return fmt.Errorf("unknown Connect frame %d", head[0])
		}
	}
}
func (h *hubClient) annotate(sid string, fields object) error {
	_, e := h.short("UpdateConversationAnnotations", object{"cascadeId": sid, "annotations": fields, "mergeAnnotations": true})
	if e != nil {
		return e
	}
	want := str(fields["permissionPreset"])
	if want == "" {
		return nil
	}
	timer := time.NewTimer(5 * time.Second)
	defer timer.Stop()
	for {
		h.summaryMu.Lock()
		row := h.summaryCache[sid]
		h.summaryMu.Unlock()
		if row.Preset == want {
			return nil
		}
		select {
		case <-h.ctx.Done():
			return h.ctx.Err()
		case <-timer.C:
			return protocolError("result_unknown", "Hub accepted the permission change but did not confirm the selected preset")
		case <-time.After(100 * time.Millisecond):
		}
	}
}
func (h *hubClient) cancelTurn(sid string) error {
	_, e := h.short("CancelCascadeInvocation", object{"cascadeId": sid})
	return e
}
func (h *hubClient) cloneModels() map[string]object {
	h.modelsMu.RLock()
	defer h.modelsMu.RUnlock()
	out := make(map[string]object, len(h.models))
	for k, v := range h.models {
		out[k] = clone(v)
	}
	return out
}
func (h *hubClient) setModels(models map[string]object) {
	h.modelsMu.Lock()
	h.models = models
	h.modelsMu.Unlock()
}
func (p *provider) readyHub(route object) (*hubClient, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	i, e := p.instanceLocked(route)
	if e != nil {
		return nil, e
	}
	if p.client == nil || i.value["status"] != "ready" {
		return nil, protocolError("not_ready", "Hub instance is not ready")
	}
	return p.client, nil
}
func (p *provider) ensureCLIHub(route object) (*hubClient, error) {
	p.cliMu.Lock()
	defer p.cliMu.Unlock()
	p.mu.Lock()
	i, e := p.instanceLocked(route)
	if e != nil {
		p.mu.Unlock()
		return nil, e
	}
	if p.stopping || p.client == nil || i.value["status"] != "ready" {
		p.mu.Unlock()
		return nil, protocolError("not_ready", "Hub instance is not ready")
	}
	if p.cliClient != nil && p.cliClient.ctx.Err() == nil {
		cli := p.cliClient
		p.mu.Unlock()
		return cli, nil
	}
	primary := p.client
	executable := primary.executable
	if executable == "" && primary.cmd != nil {
		executable = primary.cmd.Path
	}
	p.mu.Unlock()
	if executable == "" {
		if resolved, err := resolveAgy(""); err == nil {
			executable = resolved
		}
	}
	if executable == "" {
		return nil, protocolError("not_ready", "CLI Hub executable unavailable")
	}
	cli, err := acquireHub(executable, appDataDirCLI, p.onClosed)
	if err != nil {
		return nil, fmt.Errorf("start agy CLI Hub: %w", err)
	}
	cli.setModels(primary.cloneModels())
	p.mu.Lock()
	if p.stopping || p.client != primary {
		p.mu.Unlock()
		cli.close()
		return nil, protocolError("not_ready", "Hub stopped during CLI startup")
	}
	p.cliClient = cli
	p.mu.Unlock()
	return cli, nil
}
func (p *provider) hubForConversation(c *conversation) (*hubClient, error) {
	p.mu.Lock()
	i, e := p.instanceLocked(c.Route)
	primary := p.client
	sid := str(obj(c.Value["resource"])["nativeResourceId"])
	source := c.Native.Source
	loaded := c.Loaded
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	if primary == nil || i.value["status"] != "ready" {
		return nil, protocolError("not_ready", "agy instance is not ready")
	}
	if loaded == primary.generation {
		return primary, nil
	}
	diskSrc := conversationSourceOnDisk(sid)
	if diskSrc == appDataDirCLI || (diskSrc == "" && source == appDataDirCLI) {
		return p.ensureCLIHub(c.Route)
	}
	return primary, nil
}
