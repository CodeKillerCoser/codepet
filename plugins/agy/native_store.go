package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	_ "modernc.org/sqlite"
)

// Native read adapters are intentionally separate from Provider state. The
// 1.5.x store is read-only; all conversation/project identities originate in agy.
type nativeStore struct{ root string }
type nativeConversation struct {
	ID, ProjectID, Title, Preview, Cwd, Source, Status, Stamp string
	UpdatedAt                                                 int64
	Steps                                                     int64
	Active                                                    bool
}

func defaultNativeStore() *nativeStore {
	home, _ := os.UserHomeDir()
	return &nativeStore{filepath.Join(home, ".gemini")}
}
func (s *nativeStore) projectPath(id string) (string, error) {
	if id == "" || id == "." || id == ".." || strings.ContainsAny(id, "/\\\x00") {
		return "", invalid("invalid native project ID")
	}
	return filepath.Join(s.root, "config", "projects", id+".json"), nil
}
func fileObject(path string) (object, error) {
	b, e := os.ReadFile(path)
	if e != nil {
		return nil, e
	}
	if len(b) > 4*1024*1024 {
		return nil, errors.New("native configuration exceeds 4 MiB")
	}
	var v object
	if e = json.Unmarshal(b, &v); e != nil || v == nil {
		return nil, fmt.Errorf("invalid native project configuration %s", filepath.Base(path))
	}
	return v, nil
}
func localURI(uri string) (string, error) {
	u, e := url.Parse(uri)
	if e != nil || u.Scheme != "file" || (u.Host != "" && u.Host != "localhost") {
		return "", fmt.Errorf("not a local file URI")
	}
	path := filepath.FromSlash(u.Path)
	if !filepath.IsAbs(path) {
		return "", errors.New("native folder URI is not absolute")
	}
	return filepath.Clean(path), nil
}
func (s *nativeStore) project(id string) (object, error) {
	path, e := s.projectPath(id)
	if e != nil {
		return nil, e
	}
	raw, e := fileObject(path)
	if e != nil {
		if os.IsNotExist(e) {
			return nil, protocolError("not_found", "native project not found")
		}
		return nil, e
	}
	if raw["id"] != id || str(raw["name"]) == "" {
		return nil, errors.New("native project identity/name is invalid")
	}
	roots := []any{}
	for _, entry := range array(obj(raw["projectResources"])["resources"]) {
		uri := str(obj(entry)["folderUri"])
		if uri == "" {
			uri = str(obj(obj(entry)["gitFolder"])["folderUri"])
		}
		if uri == "" {
			continue
		}
		path, e := localURI(uri)
		if e != nil {
			continue
		}
		roots = append(roots, object{"path": path})
	}
	stat, e := os.Stat(path)
	if e != nil {
		return nil, e
	}
	createdAt := fileCreatedAt(stat)
	updatedAt := stat.ModTime().UnixMilli()
	if createdAt <= 0 || updatedAt <= 0 {
		return nil, errors.New("native project file has invalid timestamps")
	}
	if updatedAt < createdAt {
		updatedAt = createdAt
	}
	return object{"nativeId": id, "name": raw["name"], "roots": roots, "metadata": object{}, "position": 0, "createdAt": createdAt, "updatedAt": updatedAt}, nil
}
func (s *nativeStore) projects() ([]object, error) {
	directory := filepath.Join(s.root, "config", "projects")
	entries, e := os.ReadDir(directory)
	if e != nil {
		if os.IsNotExist(e) {
			return []object{}, nil
		}
		return nil, e
	}
	projects := []object{}
	for _, entry := range entries {
		if entry.IsDir() || !strings.HasSuffix(entry.Name(), ".json") {
			continue
		}
		value, e := s.project(strings.TrimSuffix(entry.Name(), ".json"))
		if e != nil {
			return nil, e
		}
		projects = append(projects, value)
	}
	sort.Slice(projects, func(i, j int) bool {
		a, b := str(projects[i]["name"]), str(projects[j]["name"])
		if a == b {
			return str(projects[i]["nativeId"]) < str(projects[j]["nativeId"])
		}
		return a < b
	})
	for i, value := range projects {
		value["position"] = i
	}
	return projects, nil
}
func (s *nativeStore) renameNewProject(id, name string) error {
	path, e := s.projectPath(id)
	if e != nil {
		return e
	}
	v, e := fileObject(path)
	if e != nil {
		return e
	}
	if v["id"] != id {
		return errors.New("native project identity changed")
	}
	// Only used immediately after our CLI created this project. Preserve every
	// unknown field, including native permission grants, environments and settings.
	v["name"] = name
	return atomicJSON(path, v)
}
func atomicJSON(path string, value any) error {
	b, e := json.MarshalIndent(value, "", "  ")
	if e != nil {
		return e
	}
	f, e := os.CreateTemp(filepath.Dir(path), ".codepet-atomic-*")
	if e != nil {
		return e
	}
	tmp := f.Name()
	defer os.Remove(tmp)
	if e = f.Chmod(0600); e == nil {
		_, e = f.Write(append(b, '\n'))
	}
	if e == nil {
		e = f.Sync()
	}
	ce := f.Close()
	if e == nil {
		e = ce
	}
	if e != nil {
		return e
	}
	return os.Rename(tmp, path)
}
func timestamp(value any) int64 {
	text := fmt.Sprint(value)
	for _, layout := range []string{time.RFC3339Nano, "2006-01-02 15:04:05.999999999-07:00", "2006-01-02 15:04:05.999999999Z07:00", "2006-01-02 15:04:05.999999999 -0700 MST", "2006-01-02 15:04:05.999999999"} {
		if t, e := time.Parse(layout, text); e == nil {
			if t.Year() < 1970 {
				return 0
			}
			return t.UnixMilli()
		}
	}
	return 0
}
func (s *nativeStore) summaries() ([]nativeConversation, error) {
	selected := map[string]nativeConversation{}
	for _, source := range []string{"antigravity-cli", "antigravity"} {
		path := filepath.Join(s.root, source, "conversation_summaries.db")
		if _, e := os.Stat(path); e != nil {
			if os.IsNotExist(e) {
				continue
			}
			return nil, e
		}
		u := url.URL{Scheme: "file", Path: filepath.ToSlash(path)}
		db, e := sql.Open("sqlite", u.String()+"?mode=ro&_pragma=busy_timeout(1500)")
		if e != nil {
			return nil, e
		}
		db.SetMaxOpenConns(1)
		ctx, cancel := context.WithTimeout(context.Background(), 4*time.Second)
		rows, e := db.QueryContext(ctx, `SELECT conversation_id,project_id,title,preview,workspace_uris,CAST(last_modified_time AS TEXT),status,not_fully_idle,step_count FROM conversation_summaries WHERE nesting_depth=0 AND parent_conversation_id=''`)
		if e != nil {
			cancel()
			db.Close()
			return nil, fmt.Errorf("read native %s summaries: %w", source, e)
		}
		for rows.Next() {
			var n nativeConversation
			var uris, date, state string
			var busy int
			if e = rows.Scan(&n.ID, &n.ProjectID, &n.Title, &n.Preview, &uris, &date, &state, &busy, &n.Steps); e != nil {
				break
			}
			var roots []string
			if e = json.Unmarshal([]byte(uris), &roots); e != nil {
				break
			}
			for _, uri := range roots {
				if cwd, err := localURI(uri); err == nil {
					n.Cwd = cwd
					break
				}
			}
			n.UpdatedAt = timestamp(date)
			n.Source = source
			n.Stamp = digest([]any{date, n.Steps, state, busy, n.Title, n.ProjectID})
			switch state {
			case "", "CASCADE_RUN_STATUS_IDLE":
				n.Status = "idle"
			case "CASCADE_RUN_STATUS_RUNNING", "CASCADE_RUN_STATUS_ACTIVE":
				n.Status = "running"
			case "CASCADE_RUN_STATUS_WAITING_FOR_USER":
				n.Status = "waiting-user-input"
			case "CASCADE_RUN_STATUS_ERROR":
				n.Status = "error"
			default:
				n.Status = "waiting-user-input"
			}
			n.Active = busy != 0 || n.Status == "running" || n.Status == "waiting-user-input"
			if busy != 0 && n.Status == "idle" {
				n.Status = "running"
			}
			if old, ok := selected[n.ID]; !ok || n.UpdatedAt > old.UpdatedAt || (n.UpdatedAt == old.UpdatedAt && source == "antigravity-cli") {
				selected[n.ID] = n
			}
		}
		if e == nil {
			e = rows.Err()
		}
		rows.Close()
		cancel()
		db.Close()
		if e != nil {
			return nil, e
		}
	}
	out := []nativeConversation{}
	for _, n := range selected {
		out = append(out, n)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].UpdatedAt == out[j].UpdatedAt {
			return out[i].ID < out[j].ID
		}
		return out[i].UpdatedAt > out[j].UpdatedAt
	})
	return out, nil
}
func (s *nativeStore) summary(id string) (nativeConversation, error) {
	all, e := s.summaries()
	if e != nil {
		return nativeConversation{}, e
	}
	for _, n := range all {
		if n.ID == id {
			return n, nil
		}
	}
	return nativeConversation{}, protocolError("not_found", "native conversation not found")
}
