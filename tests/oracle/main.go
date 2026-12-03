// A test-only adapter for the pinned Go flagd evaluator. See README.md.
package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"

	"github.com/open-feature/flagd/core/pkg/evaluator"
	"github.com/open-feature/flagd/core/pkg/logger"
	"github.com/open-feature/flagd/core/pkg/store"
	"github.com/open-feature/flagd/core/pkg/sync"
	"go.uber.org/zap"
)

type request struct {
	Key     string         `json:"key"`
	Kind    string         `json:"kind"`
	Context map[string]any `json:"context"`
}

type result struct {
	Value    any            `json:"value"`
	Variant  string         `json:"variant"`
	Reason   string         `json:"reason"`
	Metadata map[string]any `json:"metadata"`
	Error    string         `json:"error,omitempty"`
}

func resolve(engine *evaluator.JSON, req request) result {
	ctx := context.Background()
	var out result
	var err error
	switch req.Kind {
	case "Boolean":
		out.Value, out.Variant, out.Reason, out.Metadata, err = engine.ResolveBooleanValue(ctx, "", req.Key, req.Context)
	case "Integer":
		out.Value, out.Variant, out.Reason, out.Metadata, err = engine.ResolveIntValue(ctx, "", req.Key, req.Context)
	case "Float":
		out.Value, out.Variant, out.Reason, out.Metadata, err = engine.ResolveFloatValue(ctx, "", req.Key, req.Context)
	case "String":
		out.Value, out.Variant, out.Reason, out.Metadata, err = engine.ResolveStringValue(ctx, "", req.Key, req.Context)
	case "Object":
		out.Value, out.Variant, out.Reason, out.Metadata, err = engine.ResolveObjectValue(ctx, "", req.Key, req.Context)
	default:
		value := engine.ResolveAsAnyValue(ctx, "", req.Key, req.Context)
		out.Value, out.Variant, out.Reason, out.Metadata, err = value.Value, value.Variant, value.Reason, value.Metadata, value.Error
	}
	if err != nil {
		out.Error = err.Error()
	}
	if out.Variant == "" || err != nil {
		out.Value = nil
	}
	if out.Metadata == nil {
		out.Metadata = map[string]any{}
	}
	return out
}

func run(args []string) error {
	if len(args) != 1 {
		return fmt.Errorf("usage: flagd-go-oracle RULES.json")
	}
	data, err := os.ReadFile(args[0])
	if err != nil {
		return err
	}
	log := logger.NewLogger(zap.NewNop(), false)
	state, err := store.NewStore(log, args)
	if err != nil {
		return err
	}
	var options []evaluator.JSONEvaluatorOption
	if os.Getenv("FLAGD_ORACLE_LEGACY_NUMERIC") != "1" {
		options = append(options, evaluator.WithStrictNumericRange())
	}
	engine := evaluator.NewJSON(log, state, options...)
	if err := engine.SetState(sync.DataSync{Source: args[0], FlagData: string(data)}); err != nil {
		return err
	}
	input := bufio.NewScanner(os.Stdin)
	input.Buffer(make([]byte, 4096), 4<<20)
	output := json.NewEncoder(os.Stdout)
	for input.Scan() {
		var req request
		if err := json.Unmarshal(input.Bytes(), &req); err != nil {
			return err
		}
		if err := output.Encode(resolve(engine, req)); err != nil {
			return err
		}
	}
	return input.Err()
}

func main() {
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
