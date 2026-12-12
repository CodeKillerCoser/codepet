package main

import (
	"context"
	"encoding/binary"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"sync/atomic"
	"testing"
	"time"
)

func desktopFixture(t *testing.T) (*provider, *conversation, chan object) {
	t.Helper()
	sdk, err := loadContracts()
	if err != nil {
		t.Fatal(err)
	}
	out := make(chan object, 32)
	p := newProvider(sdk, func(ev object) error {
		if ev["method"] != "event.conversationItemUpserted" {
			t.Errorf("unexpected event %s", ev["method"])
		}
		out <- obj(obj(ev["params"])["item"])
		return nil
	}, func(err error) { t.Error(err) })
	r := object{"deviceId": "dev", "providerPluginId": pluginID, "providerInstanceId": "agy-hub"}
	c := &conversation{Route: r, Value: object{"resource": routed(r, "sid"), "status": "running"}}
	p.initParams = object{"hostDeviceId": "dev"}
	p.instances[routeKey(r)] = &instance{value: object{"status": "ready"}}
	p.conversations[conversationKey(r, "sid")] = c
	return p, c, out
}

func desktopReply(text string) object {
	return object{"type": "CORTEX_STEP_TYPE_PLANNER_RESPONSE", "plannerResponse": object{"response": text}}
}

func desktopUser(id, text string) object {
	return object{"type": "CORTEX_STEP_TYPE_USER_INPUT", "userInput": object{"clientMessageId": id, "items": []any{object{"text": text}}}}
}

func TestDesktopStepsMatchSnapshotAndPreserveIdentity(t *testing.T) {
	p, c, out := desktopFixture(t)
	history := []any{desktopUser("u", "ask"), desktopReply("part")}
	p.historyFromSteps(c, history, false)
	apply := func(indices, steps []any) bool {
		return p.applyDesktopStepsLocked(c, "sid", object{"indices": indices, "steps": steps})
	}
	if !apply([]any{0, 1}, history) || len(out) != 0 {
		t.Fatal("replayed cached messages")
	}
	cmd := object{"type": "CORTEX_STEP_TYPE_RUN_COMMAND", "status": "CORTEX_STEP_STATUS_WAITING", "runCommand": object{"commandLine": "pwd"}}
	all := []any{history[0], desktopReply("partial"), desktopUser("u", "retry"), cmd, desktopUser("v", "next"), desktopReply("answer")}
	if !apply([]any{5, 3, 1, 4, 2}, []any{all[5], all[3], all[1], all[4], all[2]}) || len(out) != 5 {
		t.Fatal("unexpected number of updates", len(out))
	}
	snapshot := &conversation{Route: c.Route, Value: c.Value}
	p.historyFromSteps(snapshot, all, false)
	for _, want := range snapshot.Items[1:] {
		if got := <-out; !reflect.DeepEqual(got, want) {
			t.Fatalf("snapshot mismatch: %v vs %v", got, want)
		}
	}
	if !apply([]any{5}, []any{all[5]}) || len(out) != 0 {
		t.Fatal("duplicate frame")
	}
	if apply([]any{8}, []any{desktopReply("gap")}) || apply([]any{2}, nil) {
		t.Fatal("accepted incomplete update")
	}
	if len(out) != 0 || c.active != nil || len(p.approvals) != 0 || len(p.turnOwners) != 0 {
		t.Fatal("desktop observation acquired control")
	}
}

func TestDesktopSubscriptionReconnectAndRelease(t *testing.T) {
	p, c, out := desktopFixture(t)
	ctx, cancel := context.WithCancel(context.Background())
	var requests atomic.Int32
	ended := make(chan struct{})
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != servicePath+"StreamAgentStateUpdates" {
			t.Errorf("unexpected pull: %s", r.URL.Path)
			w.WriteHeader(404)
			return
		}
		body, err := io.ReadAll(r.Body)
		var req object
		if err != nil || len(body) < 5 || json.Unmarshal(body[5:], &req) != nil || req["conversationId"] != "sid" || req["subscriberId"] == "" {
			t.Error("bad subscription")
			return
		}
		write := func(id, text string) {
			data, _ := json.Marshal(object{"update": object{"conversationId": id, "mainTrajectoryUpdate": object{"stepsUpdate": object{"indices": []any{1}, "steps": []any{desktopReply(text)}, "totalLength": 2}}}})
			w.Write(binary.BigEndian.AppendUint32([]byte{0}, uint32(len(data))))
			w.Write(data)
			w.(http.Flusher).Flush()
		}
		n := requests.Add(1)
		write("wrong", "ignore")
		write("sid", "partial")
		if n == 1 {
			return
		}
		write("sid", "complete")
		<-r.Context().Done()
		if n == 2 {
			close(ended)
		}
	}))
	defer server.Close()
	defer cancel()
	h := &hubClient{ctx: ctx, base: server.URL, http: server.Client()}
	p.client = h
	p.historyFromSteps(c, []any{desktopUser("t", "question")}, false)
	p.mu.Lock()
	c.desktop.interested = true
	p.syncDesktopLocked(c, h, true)
	p.syncDesktopLocked(c, h, true)
	p.mu.Unlock()
	for _, want := range []string{"partial", "complete"} {
		select {
		case item := <-out:
			if obj(array(item["contents"])[0])["text"] != want || obj(item["turn"])["nativeResourceId"] != "t" {
				t.Fatal(item)
			}
		case <-time.After(4 * time.Second):
			t.Fatal("missing pushed item", want)
		}
	}
	p.mu.Lock()
	c.desktop.release()
	c.Native.Active = true
	p.syncDesktopLocked(c, h, true)
	p.mu.Unlock()
	select {
	case <-ended:
	case <-time.After(2 * time.Second):
		t.Fatal("release did not close the stream")
	}
	if requests.Load() != 2 || len(out) != 0 {
		t.Fatal("duplicate subscriptions or messages")
	}
}

func TestDesktopObservationRespectsOwnershipAndIdle(t *testing.T) {
	p, c, _ := desktopFixture(t)
	h := &hubClient{ctx: context.Background()}
	p.client = h
	// An inventory update alone must never subscribe to an unopened chat.
	p.syncDesktopLocked(c, h, true)
	if c.desktop.cancel != nil {
		t.Fatal("unopened")
	}
	for _, reason := range []string{"idle", "owner", "active", "owned-hub", "stop", "cli"} {
		t.Run(reason, func(t *testing.T) {
			c.active = nil
			delete(p.turnOwners, "sid")
			h.owned = false
			c.Native.Source = appDataDirIDE
			c.Native.Active = reason != "idle"
			p.stopping = false
			ctx, cancel := context.WithCancel(h.ctx)
			defer cancel()
			c.desktop = desktopObservation{interested: true, hub: h, ctx: ctx, cancel: cancel, lastActive: time.Now().Add(-time.Minute)}
			switch reason {
			case "owner":
				p.turnOwners["sid"] = c
			case "active":
				c.active = &activeTurn{}
			case "owned-hub":
				h.owned = true
			case "stop":
				p.stopping = true
			case "cli":
				c.Native.Source = appDataDirCLI
			}
			p.syncDesktopLocked(c, h, false)
			if ctx.Err() == nil || c.desktop.cancel != nil {
				t.Fatal("old stream still active")
			}
		})
	}
}
