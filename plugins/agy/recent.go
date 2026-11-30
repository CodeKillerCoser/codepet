package main

import (
	"encoding/base64"
	"encoding/json"
	"sort"
	"strconv"
	"strings"
	"time"
)

type readerState struct {
	Route    string            `json:"route"`
	Scope    string            `json:"scope"`
	Progress map[string]uint64 `json:"progress"`
}
type objectSnapshot struct {
	Binding, Revision string
	Values            []object
	Expires           time.Time
}

func (p *provider) routeBindingLocked(route object) string {
	i := p.instances[routeKey(route)]
	if i == nil {
		return routeKey(route)
	}
	return routeKey(route) + "/" + i.generation
}
func (p *provider) snapshotPageLocked(params object, binding string, values []object) ([]any, object, string, error) {
	var snap *objectSnapshot
	identity := ""
	offset := 0
	if token := str(params["cursor"]); token != "" {
		b, e := base64.RawURLEncoding.DecodeString(token)
		var c struct {
			ID     string `json:"id"`
			Offset int    `json:"offset"`
		}
		if e != nil || json.Unmarshal(b, &c) != nil || c.Offset < 0 {
			return nil, nil, "", protocolError("invalid_cursor", "invalid snapshot cursor")
		}
		snap = p.snapshots[c.ID]
		identity = c.ID
		offset = c.Offset
		if snap == nil || time.Now().After(snap.Expires) {
			return nil, nil, "", protocolError("conversation_cursor_expired", "snapshot expired; refresh the first page")
		}
		if snap.Binding != binding || offset > len(snap.Values) {
			return nil, nil, "", protocolError("invalid_cursor", "snapshot route, generation or query changed")
		}
	} else {
		for key, s := range p.snapshots {
			if time.Now().After(s.Expires) {
				delete(p.snapshots, key)
			}
		}
		if len(p.snapshots) >= 128 {
			oldest := ""
			for key, s := range p.snapshots {
				if oldest == "" || s.Expires.Before(p.snapshots[oldest].Expires) {
					oldest = key
				}
			}
			delete(p.snapshots, oldest)
		}
		copies := make([]object, len(values))
		for i, v := range values {
			copies[i] = clone(v)
		}
		identity = newID()
		snap = &objectSnapshot{Binding: binding, Revision: newID(), Values: copies, Expires: time.Now().Add(5 * time.Minute)}
		p.snapshots[identity] = snap
	}
	limit := int(number(params["limit"]))
	if limit == 0 {
		limit = 20
	}
	end := offset + limit
	if end > len(snap.Values) {
		end = len(snap.Values)
	}
	result := []any{}
	for _, value := range snap.Values[offset:end] {
		result = append(result, clone(value))
	}
	page := object{}
	if end < len(snap.Values) {
		b, _ := json.Marshal(object{"id": identity, "offset": end})
		page["nextCursor"] = base64.RawURLEncoding.EncodeToString(b)
	}
	return result, page, snap.Revision, nil
}
func readerKey(route object, scope string) string { return routeKey(route) + "/" + scope }
func (p *provider) readerLocked(route object, scope string) (*readerState, error) {
	key := readerKey(route, scope)
	if r := p.readers[key]; r != nil {
		return r, nil
	}
	r := &readerState{Route: routeKey(route), Scope: scope, Progress: map[string]uint64{}}
	// First observation is the durable baseline. Existing histories do not all
	// become unread merely because a new phone/reader connected.
	for key, c := range p.conversations {
		if routeKey(c.Route) == routeKey(route) {
			r.Progress[key] = c.Activity
		}
	}
	p.readers[key] = r
	if e := p.saveLocked(); e != nil {
		delete(p.readers, key)
		return nil, e
	}
	return r, nil
}
func activityVersion(c *conversation) string {
	return digest(c.Route)[:12] + ":" + str(obj(c.Value["resource"])["nativeResourceId"]) + ":" + strconv.FormatUint(c.Activity, 10)
}
func (p *provider) readStateLocked(c *conversation, r *readerState) object {
	return object{"unread": c.Activity > r.Progress[conversationKey(c.Route, str(obj(c.Value["resource"])["nativeResourceId"]))], "activityVersion": activityVersion(c)}
}
func isActive(c *conversation) bool {
	s := str(c.Value["status"])
	return s == "running" || s == "waiting-approval" || s == "waiting-user-input"
}
func (p *provider) publishActivityLocked(c *conversation) {
	if c.Activity == 0 {
		c.Activity = 1
	}
	resource := full(c.Route, str(obj(c.Value["resource"])["nativeResourceId"]))
	p.emit("event.conversationActiveChanged", object{"conversation": resource, "status": c.Value["status"], "activityVersion": activityVersion(c), "active": isActive(c), "revision": newID()})
	for _, r := range p.readers {
		if r.Route == routeKey(c.Route) {
			p.emit("event.conversationUnreadChanged", object{"conversation": resource, "readerScope": r.Scope, "readState": p.readStateLocked(c, r), "revision": newID()})
		}
	}
}
func (p *provider) bumpActivityLocked(c *conversation) { c.Activity++; p.publishActivityLocked(c) }
func (p *provider) markReadLocked(params object) (object, error) {
	c, e := p.conversationLocked(obj(params["conversation"]))
	if e != nil {
		return nil, e
	}
	r, e := p.readerLocked(c.Route, str(params["readerScope"]))
	if e != nil {
		return nil, e
	}
	version := str(params["observedActivityVersion"])
	prefix := digest(c.Route)[:12] + ":" + str(obj(c.Value["resource"])["nativeResourceId"]) + ":"
	if !strings.HasPrefix(version, prefix) {
		return nil, protocolError("invalid_activity_version", "activity identity belongs to a different conversation")
	}
	observed, e := strconv.ParseUint(strings.TrimPrefix(version, prefix), 10, 64)
	if e != nil || observed == 0 || observed > c.Activity {
		return nil, protocolError("invalid_activity_version", "invalid or future activity version")
	}
	key := conversationKey(c.Route, str(obj(c.Value["resource"])["nativeResourceId"]))
	old := r.Progress[key]
	if observed > old {
		r.Progress[key] = observed
		if e = p.saveLocked(); e != nil {
			r.Progress[key] = old
			return nil, e
		}
	}
	state := p.readStateLocked(c, r)
	p.emit("event.conversationUnreadChanged", object{"conversation": full(c.Route, str(obj(c.Value["resource"])["nativeResourceId"])), "readerScope": r.Scope, "readState": state, "revision": newID()})
	return object{"readState": state}, nil
}
func (p *provider) enumerateLocked(method string, params object) (object, error) {
	route := obj(params["route"])
	if _, e := p.instanceLocked(route); e != nil {
		return nil, e
	}
	scope := str(params["readerScope"])
	var reader *readerState
	var e error
	if method == "conversation.unread.list" {
		reader, e = p.readerLocked(route, scope)
		if e != nil {
			return nil, e
		}
	}
	ids := []string{}
	for key, c := range p.conversations {
		if routeKey(c.Route) == routeKey(route) {
			if reader != nil {
				if p.readStateLocked(c, reader)["unread"] == true {
					ids = append(ids, key)
				}
			} else if isActive(c) {
				ids = append(ids, key)
			}
		}
	}
	sort.Strings(ids)
	values := []object{}
	for _, key := range ids {
		c := p.conversations[key]
		value := object{"conversation": full(c.Route, str(obj(c.Value["resource"])["nativeResourceId"]))}
		if reader != nil {
			value["readState"] = p.readStateLocked(c, reader)
		} else {
			value["status"] = c.Value["status"]
			value["activityVersion"] = activityVersion(c)
		}
		values = append(values, value)
	}
	rows, page, revision, e := p.snapshotPageLocked(params, method+"/"+p.routeBindingLocked(route)+"/"+scope, values)
	if e != nil {
		return nil, e
	}
	return object{"conversations": rows, "pageInfo": page, "revision": revision}, nil
}
func (p *provider) searchLocked(params object) (object, error) {
	route := obj(params["route"])
	term := strings.ToLower(str(params["searchTerm"]))
	values := []object{}
	for _, c := range p.conversations {
		if routeKey(c.Route) == routeKey(route) && (strings.Contains(strings.ToLower(str(c.Value["title"])), term) || strings.Contains(strings.ToLower(str(c.Value["preview"])), term)) {
			values = append(values, c.Value)
		}
	}
	sort.Slice(values, func(i, j int) bool {
		a, b := number(values[i]["updatedAt"]), number(values[j]["updatedAt"])
		if a == b {
			return str(obj(values[i]["resource"])["nativeResourceId"]) < str(obj(values[j]["resource"])["nativeResourceId"])
		}
		return a > b
	})
	rows, page, _, e := p.snapshotPageLocked(params, "search/"+p.routeBindingLocked(route)+"/"+term, values)
	if e != nil {
		return nil, e
	}
	return object{"conversations": rows, "pageInfo": page}, nil
}
