package main

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"sort"
	"strings"
)

type pageCursor struct {
	Binding string   `json:"binding"`
	IDs     []string `json:"ids"`
	Offset  int      `json:"offset"`
}

func (p *provider) page(params object, binding string, ids []string) ([]string, object, error) {
	offset := 0
	if token := str(params["cursor"]); token != "" {
		parts := strings.Split(token, ".")
		if len(parts) != 2 {
			return nil, nil, protocolError("invalid_cursor", "invalid cursor")
		}
		b, e := base64.RawURLEncoding.DecodeString(parts[0])
		if e != nil {
			return nil, nil, protocolError("invalid_cursor", "invalid cursor")
		}
		mac := hmac.New(sha256.New, []byte(p.cursorSecret))
		mac.Write(b)
		if !hmac.Equal([]byte(parts[1]), []byte(base64.RawURLEncoding.EncodeToString(mac.Sum(nil)))) {
			return nil, nil, protocolError("invalid_cursor", "cursor belongs to a different Provider generation or was modified")
		}
		var c pageCursor
		if json.Unmarshal(b, &c) != nil || c.Binding != binding || c.Offset < 0 || c.Offset > len(c.IDs) {
			return nil, nil, protocolError("invalid_cursor", "cursor query changed")
		}
		ids = c.IDs
		offset = c.Offset
	}
	limit := int(number(params["limit"]))
	if limit == 0 {
		limit = 20
	}
	end := offset + limit
	if end > len(ids) {
		end = len(ids)
	}
	page := object{}
	if end < len(ids) {
		b, _ := json.Marshal(pageCursor{binding, ids, end})
		mac := hmac.New(sha256.New, []byte(p.cursorSecret))
		mac.Write(b)
		page["nextCursor"] = base64.RawURLEncoding.EncodeToString(b) + "." + base64.RawURLEncoding.EncodeToString(mac.Sum(nil))
	}
	return ids[offset:end], page, nil
}
func (p *provider) listLocked(params object) (object, error) {
	route := obj(params["route"])
	if _, e := p.instanceLocked(route); e != nil {
		return nil, e
	}
	filter := obj(params["projectFilter"])
	query := obj(params["query"])
	kind := str(query["kind"])
	idsQuery := map[string]bool{}
	ordered := query["orderByUpdatedAt"] == true
	if kind == "ids" {
		if filter["kind"] != "all" {
			return nil, invalid("IDs query requires all projects")
		}
		maximum := 100
		if ordered {
			maximum = 10000
		}
		if len(array(query["ids"])) > maximum {
			return nil, invalid("too many candidate IDs")
		}
		for _, id := range array(query["ids"]) {
			idsQuery[str(id)] = true
		}
	} else if kind != "" && kind != "updatedAfter" {
		return nil, protocolError("unsupported", "unknown conversation query")
	}
	var reader *readerState
	if scope := str(params["readerScope"]); scope != "" {
		var e error
		reader, e = p.readerLocked(route, scope)
		if e != nil {
			return nil, e
		}
	}
	values := []object{}
	for _, c := range p.conversations {
		if routeKey(c.Route) != routeKey(route) {
			continue
		}
		id := str(obj(c.Value["resource"])["nativeResourceId"])
		project := obj(c.Value["project"])
		switch str(filter["kind"]) {
		case "standalone":
			if len(project) != 0 {
				continue
			}
		case "project":
			if str(project["nativeResourceId"]) != str(obj(filter["project"])["nativeResourceId"]) {
				continue
			}
		case "all":
		default:
			return nil, invalid("unknown project filter")
		}
		if kind == "updatedAfter" && (c.Value["updatedAt"] == nil || number(c.Value["updatedAt"]) < number(query["updatedAfter"])) {
			continue
		}
		if kind == "ids" && !idsQuery[id] {
			continue
		}
		v := clone(c.Value)
		if reader != nil {
			v["readState"] = p.readStateLocked(c, reader)
		}
		values = append(values, v)
	}
	sort.Slice(values, func(i, j int) bool {
		a, b := values[i], values[j]
		aid, bid := str(obj(a["resource"])["nativeResourceId"]), str(obj(b["resource"])["nativeResourceId"])
		if kind == "ids" && !ordered {
			return aid < bid
		}
		at, bt := number(a["updatedAt"]), number(b["updatedAt"])
		if at == bt {
			return aid < bid
		}
		return at > bt
	})
	binding := "list/" + p.routeBindingLocked(route) + "/" + digest(object{"filter": filter, "query": query, "scope": params["readerScope"]})
	rows, page, _, e := p.snapshotPageLocked(params, binding, values)
	if e != nil {
		return nil, e
	}
	return object{"conversations": rows, "pageInfo": page}, nil
}
func (p *provider) historyLocked(params object) (object, error) {
	c, e := p.conversationLocked(obj(params["conversation"]))
	if e != nil {
		return nil, e
	}
	ids := []string{}
	seenTurns := map[string]bool{}
	for i := len(c.Turns) - 1; i >= 0; i-- {
		tid := str(obj(c.Turns[i]["resource"])["nativeResourceId"])
		if tid == "" || seenTurns[tid] {
			continue
		}
		seenTurns[tid] = true
		ids = append(ids, tid)
	}
	selected, page, e := p.page(params, "history/"+digest(params["conversation"]), ids)
	if e != nil {
		return nil, e
	}
	wanted := map[string]bool{}
	for _, id := range selected {
		wanted[id] = true
	}
	items := []any{}
	seenItems := map[string]bool{}
	for _, item := range c.Items {
		if !wanted[str(obj(item["turn"])["nativeResourceId"])] {
			continue
		}
		itemID := str(obj(item["resource"])["nativeResourceId"])
		if itemID != "" {
			if seenItems[itemID] {
				continue
			}
			seenItems[itemID] = true
		}
		items = append(items, clone(item))
	}
	return object{"conversation": clone(c.Value), "items": items, "pageInfo": page}, nil
}
