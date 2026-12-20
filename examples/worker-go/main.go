// A worker that gives the agent a tool of its own, get_time, runs it, and
// asks a person before each tool call. Standard library only.
package main

import (
	"encoding/json"
	"fmt"
	"log"
	"net/http"
	"os"
	"sort"
	"time"
)

type object = map[string]any

var getTime = object{
	"name":        "get_time",
	"description": "The time now in a time zone.",
	"input_schema": object{
		"type": "object",
		"properties": object{
			"timezone": object{"type": "string", "description": "An IANA time zone, such as Europe/Paris."},
		},
		"required": []string{"timezone"},
	},
	"kind": "get_time",
}

// Tools the person is not asked about: the worker's own file reads and subagents.
var unasked = map[string]bool{"files": true, "branch": true, "interrupt": true}

type decision struct {
	Decision      struct{ Current string }
	Branch        struct{ State *state }
	Events        []object
	Proposal      []object
	ProposalError string `json:"proposal_error"`
}

type state struct {
	Asking map[string]object `json:"asking"`
}

// decide keeps the default worker's proposal, with get_time in each
// config's tools, and each tool call asked about first, as an interrupt.
func decide(asked decision) object {
	if asked.Proposal == nil {
		failed := object{"message": asked.ProposalError}
		close := object{"type": "close", "call": asked.Decision.Current, "outcome": "error", "body": failed}
		return object{"actions": []object{close}}
	}
	st := asked.Branch.State
	if st == nil {
		st = &state{Asking: map[string]object{}}
	}
	var approved []object
	answered := map[any]bool{}
	for _, event := range asked.Events {
		call, _ := event["call"].(object)
		original, asking := st.Asking[fmt.Sprint(call["id"])]
		if event["type"] != "call.closed" || !asking {
			continue
		}
		delete(st.Asking, fmt.Sprint(call["id"]))
		if event["outcome"] == "ok" {
			approved = append(approved, original)
			answered[original["body"].(object)["tool_call_id"]] = true
		}
	}
	actions := []object{}
	for _, action := range asked.Proposal {
		body, _ := action["body"].(object)
		if config, ok := body["config"].(object); ok && action["type"] == "append" {
			if tools, listed := config["tools"]; listed {
				config["tools"] = withGetTime(tools)
			}
		}
		// An approval's close is not the tool's result, and the model waits for the tool.
		if action["type"] == "append" && body["tool_call_id"] != nil && answered[body["tool_call_id"]] {
			continue
		}
		if action["type"] == "call" && action["kind"] == "model" && len(approved) > 0 {
			continue
		}
		kind, _ := action["kind"].(string)
		if action["type"] == "call" && body["tool_call_id"] != nil && !unasked[kind] {
			ask := object{}
			for key, value := range action {
				ask[key] = value
			}
			askBody := object{"kind": kind}
			for key, value := range body {
				askBody[key] = value
			}
			ask["id"], ask["kind"], ask["body"] = fmt.Sprint("ask-", action["id"]), "interrupt", askBody
			st.Asking[ask["id"].(string)] = action
			actions = append(actions, ask)
			continue
		}
		actions = append(actions, action)
	}
	return object{"actions": append(actions, approved...), "state": st}
}

func withGetTime(listed any) []any {
	tools := []any{getTime}
	if list, ok := listed.([]any); ok {
		for _, tool := range list {
			if tool.(object)["name"] != getTime["name"] {
				tools = append(tools, tool)
			}
		}
	}
	sort.Slice(tools, func(i, j int) bool {
		return fmt.Sprint(tools[i].(object)["name"]) < fmt.Sprint(tools[j].(object)["name"])
	})
	return tools
}

type toolCall struct {
	Body struct {
		Arguments struct{ Timezone string }
	}
}

func timeIn(asked toolCall) object {
	zone, err := time.LoadLocation(asked.Body.Arguments.Timezone)
	if err != nil || asked.Body.Arguments.Timezone == "" {
		message := fmt.Sprintf("%s is not a time zone.", asked.Body.Arguments.Timezone)
		return object{"outcome": "error", "body": object{"message": message}}
	}
	return object{"outcome": "ok", "body": time.Now().In(zone).Format("Monday 2 January 2006, 15:04:05 MST")}
}

func handle[T any](answer func(T) object) http.HandlerFunc {
	token := os.Getenv("WORKER_TOKEN")
	return func(w http.ResponseWriter, r *http.Request) {
		if token != "" && r.Header.Get("Authorization") != "Bearer "+token {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		var asked T
		if err := json.NewDecoder(r.Body).Decode(&asked); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		json.NewEncoder(w).Encode(answer(asked))
	}
}

func main() {
	port := os.Getenv("PORT")
	if port == "" {
		port = "3000"
	}
	http.HandleFunc("POST /worker", handle(decide))
	http.HandleFunc("POST /get_time", handle(timeIn))
	log.Printf("worker on http://127.0.0.1:%s", port)
	log.Fatal(http.ListenAndServe("127.0.0.1:"+port, nil))
}
