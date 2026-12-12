package main

import (
	"context"
	"fmt"
	"reflect"
	"sort"
	"time"
)

// Indexed by native step, including steps which don't produce a visible item.
// Keep references to the existing projection, not another copy of Hub payloads.
type stepRef struct {
	turnID string
	item   object
}

// Guarded by provider.mu. This is observation only, never an activeTurn or a
// lease to steer, approve or interrupt the desktop's execution.
type desktopObservation struct {
	interested bool
	hub        *hubClient
	ctx        context.Context
	cancel     context.CancelFunc
	lastActive time.Time
}

func (d *desktopObservation) stop() {
	if d.cancel != nil {
		d.cancel()
	}
	*d = desktopObservation{interested: d.interested}
}

func (d *desktopObservation) release() {
	d.interested = false
	d.stop()
}

// The Remote can cache a detail view without releasing interaction on pop.
// Retire idle streams; the existing summary feed wakes them again, even if a
// short desktop turn started and ended between two inventory ticks.
func (p *provider) syncDesktopLocked(c *conversation, h *hubClient, wake bool) {
	d := &c.desktop
	if !d.interested {
		return
	}
	sid := str(obj(c.Value["resource"])["nativeResourceId"])
	i := p.instances[routeKey(c.Route)]
	if p.stopping || h != p.client || h.owned || c.Native.Source == appDataDirCLI ||
		i == nil || i.value["status"] != "ready" || c.active != nil || p.turnOwners[sid] != nil {
		d.stop()
		return
	}
	if d.hub != h {
		d.stop()
	}
	if !wake && !c.Native.Active {
		if d.cancel != nil && time.Since(d.lastActive) > 30*time.Second {
			d.stop()
		}
		return
	}
	d.lastActive = time.Now()
	if d.cancel != nil {
		return
	}
	d.hub = h
	d.ctx, d.cancel = context.WithCancel(h.ctx)
	go p.observeDesktop(d.ctx, h, c, sid)
}

func (p *provider) observeDesktop(ctx context.Context, h *hubClient, c *conversation, sid string) {
	backoff := time.Second
	for ctx.Err() == nil {
		p.mu.Lock()
		// Reuse the snapshot taken on acquire. Include a tail overlap for
		// in-place edits; omit the end bound so newly appended steps arrive.
		start := max(0, len(c.stepRefs)-64)
		p.mu.Unlock()
		stream, cancel := context.WithCancel(ctx)
		args := object{"conversationId": sid, "subscriberId": newID(),
			"initialStepsPageBounds": object{"startIndex": start},
			"trajectoryVerbosity":    "CLIENT_TRAJECTORY_VERBOSITY_PROD_UI"}
		_ = h.subscribe(stream, "StreamAgentStateUpdates", args, func(msg object) {
			update := obj(msg["update"])
			if id := str(update["conversationId"]); id != "" && id != sid {
				return
			}
			frame := obj(obj(update["mainTrajectoryUpdate"])["stepsUpdate"])
			if len(frame) == 0 {
				return
			}
			c.op.Lock()
			defer c.op.Unlock()
			p.mu.Lock()
			defer p.mu.Unlock()
			if stream.Err() != nil || c.desktop.ctx != ctx || p.client != h || c.active != nil || p.turnOwners[sid] != nil {
				return
			}
			if !p.applyDesktopStepsLocked(c, sid, frame) {
				// A gap requires a fresh subscription snapshot, never a history RPC.
				cancel()
			}
		})
		cancel()
		select {
		case <-ctx.Done():
			return
		case <-time.After(backoff):
			backoff = min(backoff*2, 8*time.Second)
		}
	}
}

// Each native update contains replacement steps, not text to concatenate.
// Apply in absolute index order so a new user step binds its following reply.
func (p *provider) applyDesktopStepsLocked(c *conversation, sid string, frame object) bool {
	indices, steps := array(frame["indices"]), array(frame["steps"])
	if len(indices) != len(steps) {
		return false
	}
	order := make([]int, len(indices))
	for i := range indices {
		order[i] = i
	}
	sort.Slice(order, func(i, j int) bool { return number(indices[order[i]]) < number(indices[order[j]]) })
	for _, pos := range order {
		index := int(number(indices[pos]))
		step := obj(steps[pos])
		if index < 0 || index > len(c.stepRefs) || str(step["type"]) == "" {
			return false
		}
		if index == len(c.stepRefs) {
			c.stepRefs = append(c.stepRefs, stepRef{})
		}
		ref := &c.stepRefs[index]
		id := fmt.Sprintf("%s-step-%d", sid, index)
		tid := ref.turnID
		if tid == "" && index > 0 {
			tid = c.stepRefs[index-1].turnID
		}
		duplicateUser := false
		if step["type"] == "CORTEX_STEP_TYPE_USER_INPUT" || tid == "" {
			tid = firstText(str(obj(step["userInput"])["clientMessageId"]), id+"-turn")
			if mapped := c.Steered[tid]; mapped != "" {
				tid = mapped
			}
			for _, prev := range c.stepRefs[:index] {
				if prev.turnID == tid && obj(prev.item["resource"])["nativeResourceId"] == tid+"-user" {
					duplicateUser = true
					break
				}
			}
		}
		turn := object{"resource": routed(c.Route, tid)}
		item := projectStep(c, turn, tid, id, step, duplicateUser)
		ref.turnID = tid
		if item == nil || reflect.DeepEqual(ref.item, item) {
			continue
		}
		ref.item = item
		p.emit("event.conversationItemUpserted", object{"item": item})
	}
	return true
}
