package main

import (
	"bytes"
	"embed"
	"encoding/json"
	"fmt"
	"io/fs"
	"net/url"
	"path"

	jsonschema "github.com/santhosh-tekuri/jsonschema/v6"
)

// contract is copied verbatim from the installed App, not from a source checkout.
//
//go:embed contract
var contract embed.FS

type object = map[string]any

type contracts struct {
	requests, responses, events map[string]*jsonschema.Schema
	manifest                    *jsonschema.Schema
}

func loadContracts() (*contracts, error) {
	c := jsonschema.NewCompiler()
	err := fs.WalkDir(contract, "contract", func(p string, d fs.DirEntry, e error) error {
		if e != nil {
			return e
		}
		if d.IsDir() || path.Ext(p) != ".json" {
			return nil
		}
		if !bytes.HasSuffix([]byte(p), []byte(".schema.json")) {
			return nil
		}
		b, e := contract.ReadFile(p)
		if e != nil {
			return e
		}
		v, e := jsonschema.UnmarshalJSON(bytes.NewReader(b))
		if e != nil {
			return e
		}
		return c.AddResource(v.(map[string]any)["$id"].(string), v)
	})
	if err != nil {
		return nil, err
	}
	out := &contracts{requests: map[string]*jsonschema.Schema{}, responses: map[string]*jsonschema.Schema{}, events: map[string]*jsonschema.Schema{}}
	for _, r := range []struct {
		file, entries, field string
		target               map[string]*jsonschema.Schema
	}{
		{"methods.json", "methods", "request", out.requests}, {"methods.json", "methods", "response", out.responses}, {"events.json", "events", "payload", out.events},
	} {
		b, e := contract.ReadFile("contract/protocol/sdk/provider/" + r.file)
		if e != nil {
			return nil, e
		}
		var registry object
		if e = json.Unmarshal(b, &registry); e != nil {
			return nil, e
		}
		base, _ := url.Parse("https://code-pet.dev/provider-sdk/v2/protocol/sdk/provider/" + r.file)
		for _, entry := range array(registry[r.entries]) {
			ent := obj(entry)
			ref, _ := url.Parse(str(obj(ent[r.field])["$ref"]))
			schema, e := c.Compile(base.ResolveReference(ref).String())
			if e != nil {
				return nil, e
			}
			r.target[str(ent["name"])] = schema
		}
	}
	var e error
	out.manifest, e = c.Compile("https://code-pet.dev/provider-sdk/v2/protocol/manifest.schema.json")
	return out, e
}
func validate(schema *jsonschema.Schema, v any) error {
	if schema == nil {
		return fmt.Errorf("unregistered method")
	}
	b, e := json.Marshal(v)
	if e != nil {
		return e
	}
	data, e := jsonschema.UnmarshalJSON(bytes.NewReader(b))
	if e != nil {
		return e
	}
	return schema.Validate(data)
}
func obj(v any) object {
	if m, ok := v.(map[string]any); ok {
		return m
	}
	return object{}
}
func str(v any) string  { s, _ := v.(string); return s }
func array(v any) []any { a, _ := v.([]any); return a }
func number(v any) int64 {
	switch n := v.(type) {
	case float64:
		return int64(n)
	case int64:
		return n
	case int:
		return int64(n)
	case json.Number:
		i, _ := n.Int64()
		return i
	}
	return 0
}
func clone(v object) object {
	b, _ := json.Marshal(v)
	var m object
	_ = json.Unmarshal(b, &m)
	return m
}
