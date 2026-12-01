//go:build rcpintegration && !windows

package main

import (
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"strings"
	"testing"

	"github.com/gorilla/websocket"
)

func TestPackagedRCP(t *testing.T) {
	host, client := make(chan *websocket.Conn, 1), make(chan *websocket.Conn, 1)
	stop := make(chan struct{})
	upgrader := websocket.Upgrader{}
	relay := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		send, receive := host, client
		switch r.URL.Query().Get("role") {
		case "client":
			send, receive = client, host
		case "daemon":
		default:
			http.Error(w, "unknown role", http.StatusBadRequest)
			return
		}
		conn, err := upgrader.Upgrade(w, r, nil)
		if err != nil {
			return
		}
		defer conn.Close()
		select {
		case send <- conn:
		case <-stop:
			return
		}
		var peer *websocket.Conn
		select {
		case peer = <-receive:
		case <-stop:
			return
		}
		for {
			kind, frame, err := conn.ReadMessage()
			if err != nil {
				return
			}
			if len(frame) > 4096+33 {
				t.Error("encrypted RCP frame exceeded negotiated message limit")
				return
			}
			if peer.WriteMessage(kind, frame) != nil {
				return
			}
		}
	}))
	defer relay.Close()
	defer close(stop)
	cmd := exec.CommandContext(t.Context(), "node", "--test", "--test-name-pattern=negotiated RCP", "scripts/native-sharing-flow.mjs")
	cmd.Dir = "../.."
	cmd.Env = append(os.Environ(), "DIM_TEST_RCP_RELAY=ws"+strings.TrimPrefix(relay.URL, "http"))
	cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
	if err := cmd.Run(); err != nil {
		t.Fatal(err)
	}
}
