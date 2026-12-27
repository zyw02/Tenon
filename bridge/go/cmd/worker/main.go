package main

import (
	"encoding/json"
	"errors"
	"log"
	"os"

	"git.xiling.dev/Tenon/kernel/bridge/go"
)

type render string

func (render) Close() {}
func (color render) Handle(ctx *bridge.Ctx, method string, input json.RawMessage) (any, error) {
	if method == "pid" {
		return os.Getpid(), nil
	}
	result, err := ctx.Call("lookup", "label", input)
	if err != nil {
		return nil, err
	}
	var text string
	if err = json.Unmarshal(result, &text); err != nil {
		return nil, err
	}
	return string(color) + "/" + text, nil
}
func main() {
	err := bridge.Stdio(map[string]bridge.Plugin{"format": {
		Provide: bridge.Service{Key: "render", Major: 1, Methods: map[string]uint8{"format": 1, "pid": 0}},
		Inject:  []bridge.Service{{Key: "lookup", Major: 1, Methods: map[string]uint8{"label": 1}}},
		Activate: func(config json.RawMessage) (bridge.Handler, error) {
			var color string
			if json.Unmarshal(config, &color) != nil || (color != "blue" && color != "green") {
				return nil, errors.New("invalid color")
			}
			return render(color), nil
		},
	}})
	if err != nil {
		log.Fatal(err)
	}
}
