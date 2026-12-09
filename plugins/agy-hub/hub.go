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
	"os/exec"
	"strconv"
	"strings"
	"sync"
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
	cmd                                          *exec.Cmd
	generation, version, appDataDir, base, token string
	http                                         *http.Client
	ctx                              context.Context
	stop                             context.CancelFunc
	exited                           chan struct{}
	modelsMu                         sync.RWMutex
	models                           map[string]object
	summaryMu                        sync.Mutex
	summaryCache                     map[string]nativeConversation
	ignoredSummaries                 map[string]bool
	summaryReady                     chan struct{}
	summaryErr                       error
	diskProbeMu                      sync.Mutex
	diskProbed                       map[string]diskFileStamp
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
	h := &hubClient{version: strings.TrimSpace(string(version)), appDataDir: appDataDir, base: "http://127.0.0.1:" + port, token: newID() + newID(), ctx: lifetime, stop: stop, exited: make(chan struct{}), generation: newID(), models: map[string]object{}, ignoredSummaries: map[string]bool{}, summaryReady: make(chan struct{}), diskProbed: map[string]diskFileStamp{},
		http: &http.Client{Transport: &http.Transport{MaxIdleConnsPerHost: 16}, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}}
	h.cmd = exec.Command(executable, "--hub", "--hub-port="+port, "--app_data_dir="+appDataDir)
	h.cmd.Env = append(hubProxyEnvironment(), "AGY_ENABLE_HUB=1", "AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP=1", "ANTIGRAVITY_SERVER_CSRF_TOKEN="+h.token)
	prepareProcess(h.cmd)
	if err = h.cmd.Start(); err != nil {
		stop()
		return nil, err
	}
	go func() { _ = h.cmd.Wait(); stop(); h.http.CloseIdleConnections(); close(h.exited); onClosed(h) }()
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
	h.stop()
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
	var executable string
	if primary.cmd != nil {
		executable = primary.cmd.Path
	}
	p.mu.Unlock()
	if executable == "" {
		return nil, protocolError("not_ready", "CLI Hub executable unavailable")
	}
	cli, err := launchHub(executable, appDataDirCLI, p.onClosed)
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
