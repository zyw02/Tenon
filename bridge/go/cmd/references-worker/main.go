// Native Bridge process for the shared cross-language reference tests.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"sync/atomic"
	"time"

	bridge "git.xiling.dev/Tenon/kernel/bridge/go"
)

const handles = "test.handles"

type fixture struct{}

func (fixture) Close() {}
func (fixture) Handle(c *bridge.Ctx, method string, payload json.RawMessage) (any, error) {
	if method == "verify" {
		return true, verify(c)
	}
	p, err := c.Publisher()
	if err != nil {
		return nil, err
	}
	switch method {
	case "callback":
		var label string
		if err := json.Unmarshal(payload, &label); err != nil {
			return nil, err
		}
		return p.Function(func(_ *bridge.Ctx, args json.RawMessage) (any, error) {
			return []any{label, args}, nil
		})
	case "object":
		var counter atomic.Int64
		return p.Object(func(_ *bridge.Ctx, op bridge.ObjectOperation) (any, error) {
			if !op.Method && op.Name == "n" {
				return counter.Load(), nil
			}
			var args []int64
			if op.Method && op.Name == "add" && json.Unmarshal(op.Payload, &args) == nil && len(args) == 1 {
				return counter.Add(args[0]), nil
			}
			return nil, errors.New("unknown operation")
		})
	case "deferred":
		return p.Future(5*time.Second, func(context.Context) (any, error) { return 42, nil })
	case "revoke":
		var r bridge.Reference
		if err := json.Unmarshal(payload, &r); err != nil {
			return nil, err
		}
		return nil, p.Revoke(r)
	}
	return nil, errors.New("unknown method")
}

func verify(c *bridge.Ctx) error {
	fetch := func(name string, args ...any) (bridge.Reference, error) {
		raw, err := c.Call(handles, name, args...)
		if err != nil {
			return bridge.Reference{}, err
		}
		var r bridge.Reference
		err = json.Unmarshal(raw, &r)
		return r, err
	}
	cb, err := fetch("callback", "blue")
	if err != nil {
		return err
	}
	if v, err := cb.Call(c, []any{4, "text"}); err != nil || string(v) != `["blue",[4,"text"]]` {
		return errors.New("callback failed")
	}
	sibling, err := cb.Retain(c)
	if err != nil {
		return err
	}
	if err := cb.Release(c); err != nil {
		return err
	}
	if _, err := cb.Call(c, 1); err == nil {
		return errors.New("released callback still live")
	}
	if v, err := sibling.Call(c, []int{2}); err != nil || string(v) != `["blue",[2]]` {
		return errors.New("retained callback failed")
	}
	if err := sibling.Release(c); err != nil {
		return err
	}

	obj, err := fetch("object")
	if err != nil {
		return err
	}
	if v, err := obj.Get(c, "n"); err != nil || string(v) != "0" {
		return errors.New("initial property")
	}
	if v, err := obj.Method(c, "add", []int{7}); err != nil || string(v) != "7" {
		return errors.New("method")
	}
	if v, err := obj.Get(c, "n"); err != nil || string(v) != "7" {
		return errors.New("updated property")
	}
	if _, err := obj.Method(c, "not-granted", nil); err == nil {
		return errors.New("unexpected method")
	}
	if err := obj.Release(c); err != nil {
		return err
	}
	if _, err := obj.Get(c, "n"); err == nil {
		return errors.New("released object still live")
	}

	future, err := fetch("deferred")
	if err != nil {
		return err
	}
	other, err := future.Retain(c)
	if err != nil {
		return err
	}
	await := func(r bridge.Reference) error {
		v, err := r.Await(c)
		if err != nil || string(v) != "42" {
			return errors.New("future failed")
		}
		return nil
	}
	done := make(chan error, 1)
	go func() { done <- await(future) }()
	if err := errors.Join(await(other), <-done); err != nil {
		return err
	}
	if err := future.Release(c); err != nil {
		return err
	}
	if err := await(other); err != nil {
		return err
	}
	return other.Release(c)
}

func main() {
	plugin := bridge.Plugin{Activate: func(config json.RawMessage) (bridge.Handler, error) {
		if string(config) != "null" {
			return nil, errors.New("expected null config")
		}
		return fixture{}, nil
	}}
	service := bridge.Service{Key: handles, Major: 1, Methods: map[string]uint8{"callback": 1, "object": 0, "deferred": 0}}
	switch os.Args[1] {
	case "reader":
		plugin.Provide = bridge.Service{Key: "test.check", Major: 1, Methods: map[string]uint8{"verify": 0}}
		plugin.Inject = []bridge.Service{service, bridge.ReferenceGrant()}
	case "origin":
		service.Methods["revoke"] = 1
		plugin.ReferenceCapacity = 4
		plugin.Provide = service
	default:
		os.Exit(2)
	}
	if err := bridge.Stdio(map[string]bridge.Plugin{"probe": plugin}); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
