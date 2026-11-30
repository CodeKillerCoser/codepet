package main

import (
	"os"
	"path/filepath"
	"testing"
)

func TestNativeProjectValuesHaveUsableTimesAndGitRoots(t *testing.T) {
	h := newHarness(t, t.TempDir())
	root := t.TempDir()
	id := "native-git-project"
	path := filepath.Join(h.p.store.root, "config", "projects", id+".json")
	if e := os.MkdirAll(filepath.Dir(path), 0700); e != nil {
		t.Fatal(e)
	}
	raw := object{"id": id, "name": "Existing Git project", "projectResources": object{"resources": []any{
		object{"gitFolder": object{"folderUri": "file://" + filepath.ToSlash(root), "defaultBranch": "main"}},
	}}}
	if e := atomicJSON(path, raw); e != nil {
		t.Fatal(e)
	}
	assertProject := func(v object) {
		t.Helper()
		if number(v["createdAt"]) <= 0 || number(v["updatedAt"]) < number(v["createdAt"]) {
			t.Fatalf("unusable project timestamps: %v", v)
		}
		roots := array(v["roots"])
		if len(roots) != 1 || obj(roots[0])["path"] != root {
			t.Fatalf("native Git folder missing: %v", v)
		}
	}
	got := h.call(t, "project.get", object{"project": full(h.route, id)})
	assertProject(obj(got["project"]))
	list := h.call(t, "project.list", object{"route": h.route})
	if len(array(list["projects"])) != 1 {
		t.Fatal(list)
	}
	assertProject(obj(array(list["projects"])[0]))
}

func TestProjectCreateRetryRefreshesPersistedProjection(t *testing.T) {
	h := newHarness(t, t.TempDir())
	t.Setenv("AGY_FIXTURE_NATIVE_ROOT", h.p.store.root)
	params := object{"route": h.route, "idempotencyKey": "old-project-dto", "name": "Native project", "roots": []any{object{"path": t.TempDir()}}, "metadata": object{}}
	created := h.call(t, "project.create", params)
	id := str(obj(obj(created["project"])["resource"])["nativeResourceId"])
	h.p.mu.Lock()
	key := routeKey(h.route) + "/project/old-project-dto"
	op := h.p.operations[key]
	obj(op.Result["project"])["createdAt"] = 0
	obj(op.Result["project"])["roots"] = []any{}
	h.p.operations[key] = op
	h.p.mu.Unlock()
	retried := obj(h.call(t, "project.create", params)["project"])
	if str(obj(retried["resource"])["nativeResourceId"]) != id || number(retried["createdAt"]) <= 0 || len(array(retried["roots"])) != 1 {
		t.Fatal("retry returned an obsolete project projection", retried)
	}
}

func TestLocalProjectsExcludeNativeVirtualProjectWithoutChangingItsData(t *testing.T) {
	h := newHarness(t, t.TempDir())
	directory := filepath.Join(h.p.store.root, "config", "projects")
	if e := os.MkdirAll(directory, 0700); e != nil {
		t.Fatal(e)
	}
	virtual := object{"id": "virtual", "name": "A virtual project", "projectResources": object{}, "sidecar": object{"keep": true}}
	path := filepath.Join(directory, "virtual.json")
	if e := atomicJSON(path, virtual); e != nil {
		t.Fatal(e)
	}
	before, _ := os.ReadFile(path)
	root := t.TempDir()
	for _, id := range []string{"b-local", "c-local"} {
		v := object{"id": id, "name": id, "projectResources": object{"resources": []any{object{"folderUri": "file://" + filepath.ToSlash(root)}}}}
		if e := atomicJSON(filepath.Join(directory, id+".json"), v); e != nil {
			t.Fatal(e)
		}
	}
	first := h.call(t, "project.list", object{"route": h.route, "limit": 1})
	second := h.call(t, "project.list", object{"route": h.route, "limit": 1, "cursor": obj(first["pageInfo"])["nextCursor"]})
	for position, page := range []object{first, second} {
		rows := array(page["projects"])
		if len(rows) != 1 {
			t.Fatal(page)
		}
		v := obj(rows[0])
		id := str(obj(v["resource"])["nativeResourceId"])
		got := obj(h.call(t, "project.get", object{"project": full(h.route, id)})["project"])
		if id == "virtual" || len(array(v["roots"])) == 0 || number(v["position"]) != int64(position) || number(got["position"]) != int64(position) {
			t.Fatal("local project paging/get projection differs", page, got)
		}
	}
	if obj(second["pageInfo"])["nextCursor"] != nil && str(obj(second["pageInfo"])["nextCursor"]) != "" {
		t.Fatal("virtual project leaked into pagination", second)
	}
	for _, method := range []string{"project.get", "conversation.create"} {
		params := object{"project": full(h.route, "virtual")}
		if method == "conversation.create" {
			params["route"] = h.route
			params["permissionLevel"] = "default"
		}
		_, e := h.p.handle(method, params)
		failure, ok := e.(*rpcError)
		if !ok || obj(failure.Data)["code"] != "unsupported" {
			t.Fatalf("%s did not explain local-project limitation: %v", method, e)
		}
	}
	after, _ := os.ReadFile(path)
	if string(before) != string(after) {
		t.Fatal("virtual native project was changed")
	}
}
