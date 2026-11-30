package main

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"sync"
	"time"
)

const pluginID = "dev.codepet.agy.go"
const version = "0.2.3"

func newID() string {
	b := make([]byte, 16)
	if _, e := rand.Read(b); e != nil {
		panic(e)
	}
	return hex.EncodeToString(b)
}
func now() int64 { return time.Now().UnixMilli() }
func digest(v any) string {
	b, _ := json.Marshal(v)
	h := sha256.Sum256(b)
	return hex.EncodeToString(h[:])
}
func protocolError(code, message string) *rpcError {
	return &rpcError{Code: -32000, Message: message, Data: object{"code": code, "message": message, "retryable": false}}
}
func invalid(message string) *rpcError { return protocolError("invalid_request", message) }
func routed(route object, native string) object {
	return object{"providerId": route["providerInstanceId"], "nativeResourceId": native}
}
func full(route object, native string) object {
	r := clone(route)
	r["nativeResourceId"] = native
	return r
}
func routeKey(route object) string {
	return str(route["deviceId"]) + "/" + str(route["providerPluginId"]) + "/" + str(route["providerInstanceId"])
}
func conversationKey(route object, native string) string { return routeKey(route) + "/" + native }

type acceptedTurn struct {
	Hash, TurnID string
	Selection    object
}
type conversation struct {
	Route         object                  `json:"route"`
	Value         object                  `json:"value"`
	Items         []object                `json:"items"`
	Turns         []object                `json:"turns"`
	Accepted      map[string]acceptedTurn `json:"accepted"`
	Loaded        string                  `json:"-"`
	Native        nativeConversation      `json:"native"`
	Activity      uint64                  `json:"activity"`
	NativeTurnIDs []string                `json:"nativeTurnIds,omitempty"`
	HistoryStamp  string                  `json:"historyStamp,omitempty"`
	LocalTitle    bool                    `json:"localTitle,omitempty"`
	replay        []object
	silent        bool
	op            sync.Mutex
	active        *activeTurn
}
type activeTurn struct {
	sendMu     sync.Mutex
	value      object
	client     *acpClient
	done       chan struct{}
	interrupt  bool
	segment    string
	accessMode string
}
type instance struct {
	value, settings object
	generation      string
}
type pendingApproval struct {
	value    object
	request  rpcMessage
	client   *acpClient
	conv     *conversation
	choices  map[string]string
	resolved bool
}

type provider struct {
	mu                 sync.Mutex
	lifecycle          sync.Mutex
	contracts          *contracts
	emitRaw            func(object) error
	fatal              func(error)
	initialized        bool
	initParams         object
	dataDir, stateFile string
	instances          map[string]*instance
	conversations      map[string]*conversation
	approvals          map[string]*pendingApproval
	client             *acpClient
	capabilities       object
	ping               object
	cursorSecret       string
	stopping           bool
	store              *nativeStore
	refreshMu          sync.Mutex
	projectMu          sync.Mutex
	operations         map[string]nativeOperation
	helpers            map[*exec.Cmd]bool
	projectMetadata    map[string]object
	readers            map[string]*readerState
	snapshots          map[string]*objectSnapshot
	refreshTimes       map[string]time.Time
	pollStarted        bool
	stopPoll           chan struct{}
}

func newProvider(c *contracts, emit func(object) error, fatal func(error)) *provider {
	return &provider{contracts: c, cursorSecret: newID(), emitRaw: emit, fatal: fatal, instances: map[string]*instance{}, conversations: map[string]*conversation{}, approvals: map[string]*pendingApproval{}, store: defaultNativeStore(), operations: map[string]nativeOperation{}, helpers: map[*exec.Cmd]bool{}, projectMetadata: map[string]object{}, readers: map[string]*readerState{}, snapshots: map[string]*objectSnapshot{}, refreshTimes: map[string]time.Time{}, stopPoll: make(chan struct{}), capabilities: object{"revision": "agy-pending", "methods": []any{}, "extensions": []any{}}}
}
func (p *provider) plugin() object {
	home, _ := os.UserHomeDir()
	return object{"pluginId": pluginID, "displayName": "Antigravity (Go)", "version": version, "defaultWorkspaceRoot": filepath.Join(home, ".codepet", "remote_workspace", "agy"), "features": []any{"agent"}, "instanceKinds": []any{"agy"}, "protocol": object{"version": 4, "minVersion": 4}}
}
func (p *provider) emit(method string, params object) {
	if e := validate(p.contracts.events[method], params); e != nil {
		p.fatal(fmt.Errorf("invalid %s event: %w", method, e))
		return
	}
	if e := p.emitRaw(object{"jsonrpc": "2.0", "method": method, "params": clone(params)}); e != nil {
		p.fatal(e)
	}
}
func (p *provider) instanceLocked(route object) (*instance, error) {
	if str(route["providerPluginId"]) != pluginID || str(route["deviceId"]) != str(p.initParams["hostDeviceId"]) {
		return nil, invalid("instance route mismatch")
	}
	i := p.instances[routeKey(route)]
	if i == nil {
		return nil, protocolError("not_found", "unknown instance")
	}
	return i, nil
}
func (p *provider) conversationLocked(resource object) (*conversation, error) {
	if _, e := p.instanceLocked(resource); e != nil {
		return nil, e
	}
	c := p.conversations[conversationKey(resource, str(resource["nativeResourceId"]))]
	if c == nil {
		return nil, protocolError("not_found", "unknown provider-managed conversation")
	}
	return c, nil
}
func (p *provider) saveLocked() error {
	if p.stateFile == "" {
		return errors.New("storage is not initialized")
	}
	b, e := json.Marshal(object{"version": 1, "conversations": p.conversations, "operations": p.operations, "projectMetadata": p.projectMetadata, "readers": p.readers})
	if e != nil {
		return e
	}
	f, e := os.CreateTemp(p.dataDir, ".agy-state-*")
	if e != nil {
		return e
	}
	tmp := f.Name()
	defer os.Remove(tmp)
	if e = f.Chmod(0600); e == nil {
		_, e = f.Write(b)
	}
	if e == nil {
		e = f.Sync()
	}
	closeErr := f.Close()
	if e == nil {
		e = closeErr
	}
	if e != nil {
		return e
	}
	return os.Rename(tmp, p.stateFile)
}
func (p *provider) initialize(params object) (object, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.initialized {
		if !reflect.DeepEqual(p.initParams, params) {
			return nil, invalid("initialize identity or directories changed")
		}
		return object{"plugin": p.plugin(), "protocol": object{"version": 4, "minVersion": 4, "selectedVersion": 4}}, nil
	}
	offer := obj(params["protocol"])
	if number(offer["minVersion"]) > 4 || number(offer["version"]) < 4 || number(offer["minVersion"]) > number(offer["version"]) {
		return nil, protocolError("protocol_version_mismatch", "Provider requires business protocol 4")
	}
	dirs := obj(params["directories"])
	data := str(dirs["data"])
	if !filepath.IsAbs(data) || !filepath.IsAbs(str(dirs["logs"])) || filepath.Dir(str(dirs["databasePath"])) != filepath.Clean(data) {
		return nil, invalid("Host must supply absolute data/logs and a database path directly in data")
	}
	if e := os.MkdirAll(data, 0700); e != nil {
		return nil, e
	}
	p.dataDir = data
	p.stateFile = filepath.Join(data, "agy-state.json")
	b, e := os.ReadFile(p.stateFile)
	if e == nil {
		var saved struct {
			Version         int                        `json:"version"`
			Conversations   map[string]*conversation   `json:"conversations"`
			Operations      map[string]nativeOperation `json:"operations"`
			ProjectMetadata map[string]object          `json:"projectMetadata"`
			Readers         map[string]*readerState    `json:"readers"`
		}
		if e = json.Unmarshal(b, &saved); e != nil || saved.Version != 1 {
			return nil, errors.New("unsupported or corrupt agy state")
		}
		p.conversations = saved.Conversations
		if saved.Operations != nil {
			p.operations = saved.Operations
		}
		if saved.ProjectMetadata != nil {
			p.projectMetadata = saved.ProjectMetadata
		}
		if saved.Readers != nil {
			p.readers = saved.Readers
		}
		if p.conversations == nil {
			p.conversations = map[string]*conversation{}
		}
		for _, c := range p.conversations {
			selection := obj(c.Value["selection"])
			if selection == nil {
				selection = object{}
			}
			c.Value["permissionLevel"] = migrateAccessSelection(selection, str(c.Value["permissionLevel"]))
			c.Value["selection"] = selection
			for _, receipt := range c.Accepted {
				if receipt.Selection != nil {
					migrateAccessSelection(receipt.Selection, "")
				}
			}
			if c.Activity == 0 {
				c.Activity = 1
			}
			if len(c.NativeTurnIDs) == 0 {
				for _, t := range c.Turns {
					c.NativeTurnIDs = append(c.NativeTurnIDs, str(obj(t["resource"])["nativeResourceId"]))
				}
			}
			if c.Accepted == nil {
				c.Accepted = map[string]acceptedTurn{}
			}
			for _, t := range c.Turns {
				if !terminal(str(t["status"])) {
					t["status"] = "failed"
					t["completedAt"] = now()
					t["error"] = object{"code": "provider_restarted", "message": "Provider restarted during an accepted turn; input was not resubmitted", "retryable": false}
				}
			}
			delete(c.Value, "activeTurn")
			if str(c.Value["status"]) == "running" || str(c.Value["status"]) == "waiting-approval" {
				c.Value["status"] = "error"
			}
		}
	} else if !os.IsNotExist(e) {
		return nil, e
	}
	if e = p.saveLocked(); e != nil {
		return nil, e
	}
	p.initParams = clone(params)
	p.initialized = true
	return object{"plugin": p.plugin(), "protocol": object{"version": 4, "minVersion": 4, "selectedVersion": 4}}, nil
}
func (p *provider) handle(method string, params object) (object, error) {
	if method == "provider.initialize" {
		return p.initialize(params)
	}
	p.mu.Lock()
	ready := p.initialized && !p.stopping
	p.mu.Unlock()
	if !ready {
		return nil, protocolError("not_initialized", "Provider is not ready")
	}
	switch method {
	case "project.list", "project.get", "project.create":
		return p.projectRequest(method, params)
	case "conversation.get":
		return p.getConversation(params)
	case "conversation.list", "conversation.search", "conversation.active.list", "conversation.unread.list":
		if e := p.refreshNative(obj(params["route"]), false); e != nil {
			return nil, e
		}
	case "conversation.acquireInteraction", "conversation.releaseInteraction", "turn.start", "conversation.markRead":
		if e := p.refreshNative(obj(params["conversation"]), false); e != nil {
			return nil, e
		}
	}
	switch method {
	case "instance.start":
		return p.startInstance(params)
	case "instance.stop", "instance.destroy":
		return p.stopInstance(params, method == "instance.destroy")
	case "conversation.create":
		return p.createConversation(params)
	case "conversation.acquireInteraction":
		return p.acquire(params)
	case "turn.start":
		return p.startTurn(params)
	case "turn.interrupt":
		return p.interrupt(params)
	case "approval.resolve":
		return p.resolveApproval(params)
	case "provider.shutdown":
		p.shutdown()
		return object{"accepted": true}, nil
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	switch method {
	case "provider.describe":
		return object{"plugin": p.plugin()}, nil
	case "provider.ping":
		if p.ping != nil {
			old, newc := obj(p.ping["clients"]), obj(params["clients"])
			if params["hostSessionId"] != p.ping["hostSessionId"] || number(params["sequence"]) <= number(p.ping["sequence"]) || number(newc["revision"]) < number(old["revision"]) || (number(newc["revision"]) == number(old["revision"]) && !reflect.DeepEqual(newc, old)) {
				return nil, invalid("invalid heartbeat sequence, session or snapshot revision")
			}
		}
		p.ping = clone(params)
		return object{"sequence": params["sequence"], "clientsRevision": obj(params["clients"])["revision"]}, nil
	case "instance.create":
		route := obj(params["route"])
		if str(route["providerPluginId"]) != pluginID || route["deviceId"] != p.initParams["hostDeviceId"] || params["instanceKind"] != "agy" {
			return nil, invalid("invalid instance identity")
		}
		if i := p.instances[routeKey(route)]; i != nil {
			if !reflect.DeepEqual(i.settings, params["settings"]) {
				return nil, invalid("instance settings changed; destroy first")
			}
			return object{"instance": clone(i.value)}, nil
		}
		settings := obj(params["settings"])
		for k := range settings {
			if k != "agyExecutable" {
				return nil, invalid("unsupported setting: " + k)
			}
		}
		i := &instance{settings: clone(settings), value: object{"route": route, "pluginId": pluginID, "instanceKind": "agy", "displayName": params["displayName"], "harness": object{"id": "agy", "displayName": "Antigravity CLI"}, "status": "created", "capabilities": p.capabilities}}
		p.instances[routeKey(route)] = i
		return object{"instance": clone(i.value)}, nil
	case "instance.capabilities":
		i, e := p.instanceLocked(obj(params["route"]))
		if e != nil {
			return nil, e
		}
		return object{"capabilities": clone(obj(i.value["capabilities"]))}, nil
	case "runtime.getInstalled":
		return object{"selectionRequired": false, "harnessList": []any{}, "selected": nil, "scanning": false}, nil
	case "conversation.list":
		return p.listLocked(params)
	case "conversation.search":
		return p.searchLocked(params)
	case "conversation.active.list", "conversation.unread.list":
		return p.enumerateLocked(method, params)
	case "conversation.markRead":
		return p.markReadLocked(params)
	case "conversation.releaseInteraction":
		if _, e := p.conversationLocked(obj(params["conversation"])); e != nil {
			return nil, e
		}
		return object{"released": true}, nil
	default:
		return nil, &rpcError{Code: -32601, Message: "unsupported method: " + method}
	}
}
func terminal(status string) bool {
	return status == "completed" || status == "failed" || status == "interrupted"
}
func (p *provider) shutdown() {
	// Revoke and terminate helpers before waiting for lifecycle operations that
	// may themselves be waiting for those helpers.
	p.mu.Lock()
	if !p.stopping {
		close(p.stopPoll)
	}
	p.stopping = true
	for cmd := range p.helpers {
		killProcess(cmd)
	}
	p.mu.Unlock()
	p.lifecycle.Lock()
	defer p.lifecycle.Unlock()
	p.mu.Lock()
	a := p.client
	p.client = nil
	p.mu.Unlock()
	if a != nil {
		a.close()
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	for _, c := range p.conversations {
		if c.active != nil {
			p.finishLocked(c, "failed", errors.New("Provider stopped"))
		}
	}
	if p.initialized {
		if e := p.saveLocked(); e != nil {
			fmt.Fprintln(os.Stderr, "agy state:", e)
		}
	}
}
func callShort(a *acpClient, method string, params object) (object, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 25*time.Second)
	defer cancel()
	return a.call(ctx, method, params)
}
