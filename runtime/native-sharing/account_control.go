package main

import (
	"context"
	"errors"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"time"

	"github.com/gorilla/websocket"
)

const maxAccountPeers = 8

type accountControlEvent struct {
	Type           string        `json:"type"`
	Ticket         accountTicket `json:"ticket"`
	AwaitHostReady bool          `json:"awaitHostReady"`
}

func serveAccountSharing(ctx context.Context, dir, runtimeDir, endpoint string, changed <-chan struct{}) {
	backoff := time.Second
	for ctx.Err() == nil {
		var saved sharingHost
		if load(filepath.Join(dir, "rcp-host.json"), &saved) == nil && saved.Enabled {
			v, err := hostSession(ctx, dir, []string{"control"}, nil, nil, readHostLogin)
			if err == nil && v.control != nil {
				start := time.Now()
				_ = accountPresence(ctx, dir, runtimeDir, endpoint, v, changed)
				if time.Since(start) > 30*time.Second {
					backoff = time.Second
				}
			}
		} else {
			backoff = time.Second
		}
		select {
		case <-ctx.Done():
			return
		case <-changed:
			backoff = time.Second
		case <-time.After(backoff):
			backoff = min(30*time.Second, 2*backoff)
		}
	}
}

func accountPresence(parent context.Context, dir, runtimeDir, endpoint string, v hostView, changed <-chan struct{}) error {
	ctx, cancel := context.WithCancel(parent)
	defer cancel()
	state := v.control
	op := accountOperation{Action: "presence", Manager: state.Manager, ComputerID: state.ComputerID, AccessToken: state.Token.AccessToken}
	id := "native-" + state.ComputerID
	reg := struct {
		DeviceID     string   `json:"deviceId"`
		Label        string   `json:"label"`
		Scope        string   `json:"scope"`
		RootHash     string   `json:"rootHash"`
		RootLabel    string   `json:"rootLabel"`
		Capabilities []string `json:"capabilities"`
	}{state.ComputerID, "Dim", "computer", id, "Dim", []string{"dim.app-server.v4"}}
	var registered struct {
		Endpoint registeredDevice `json:"endpoint"`
	}
	if err := op.call(ctx, http.MethodPut, []string{"endpoints", id}, nil, reg, &registered); err != nil {
		return err
	}
	if registered.Endpoint.ID != id {
		return errors.New("manager registered a different endpoint")
	}
	base, err := url.Parse(state.Manager)
	if err != nil {
		return err
	}
	address := base.JoinPath("v1", "remote", "daemon", "control")
	if address.Scheme == "https" {
		address.Scheme = "wss"
	} else {
		address.Scheme = "ws"
	}
	dialer := websocket.Dialer{HandshakeTimeout: 8 * time.Second}
	ws, res, err := dialer.DialContext(ctx, address.String(), http.Header{"Authorization": {"Bearer " + state.Token.AccessToken}})
	if err != nil {
		if res != nil {
			res.Body.Close()
		}
		return errors.New("account presence unavailable")
	}
	defer ws.Close()
	stop := context.AfterFunc(ctx, func() { ws.Close() })
	defer stop()
	write := func(msg any) error { ws.SetWriteDeadline(time.Now().Add(3 * time.Second)); return ws.WriteJSON(msg) }
	hello := struct {
		Type         string   `json:"type"`
		DeviceID     string   `json:"deviceId"`
		Endpoints    []string `json:"endpoints"`
		Capabilities []string `json:"capabilities"`
	}{"daemon.hello", state.ComputerID, []string{id}, []string{"control.heartbeat", "connection.result.v1"}}
	if err = write(hello); err != nil {
		return err
	}
	ws.SetReadLimit(64 << 10)
	events := make(chan accountControlEvent)
	go func() {
		defer close(events)
		for {
			var e accountControlEvent
			if ws.ReadJSON(&e) != nil {
				return
			}
			select {
			case events <- e:
			case <-ctx.Done():
				return
			}
		}
	}()
	peers := map[string]accountPeer{}
	defer func() {
		cancel()
		for _, p := range peers {
			p.close()
		}
	}()
	refresh := time.NewTicker(2 * time.Second)
	defer refresh.Stop()
	heartbeat := time.NewTicker(10 * time.Second)
	defer heartbeat.Stop()
	wd, err := os.Getwd()
	if err != nil {
		return err
	}
	for {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-heartbeat.C:
			if err := write(struct {
				Type string `json:"type"`
			}{"control.heartbeat"}); err != nil {
				return err
			}
			continue
		case e, ok := <-events:
			if !ok {
				return errors.New("account control closed")
			}
			if e.Type != "connection.requested" {
				continue
			}
			t := e.Ticket
			code := ""
			if t.ComputerID != state.ComputerID || t.AccountID == "" || !validSegment(t.ID) || !time.Now().Before(t.ExpiresAt) {
				code = "host_not_ready"
			} else if old, exists := peers[t.AuthorizedClientID]; exists && old.ticket == t.ID {
				continue
			} else if !exists && len(peers) >= maxAccountPeers {
				code = "host_busy"
			} else if _, err := hostTicket(ctx, dir, t); err != nil {
				code = "host_not_ready"
			} else {
				p, err := mountHostTicket(ctx, dir, runtimeDir, endpoint, wd, t)
				if err != nil {
					code = "host_not_ready"
				} else {
					if exists {
						old.close()
					}
					peers[t.AuthorizedClientID] = p
				}
			}
			if e.AwaitHostReady {
				result := "ready"
				if code != "" {
					result = "failed"
				}
				msg := struct {
					Type     string `json:"type"`
					TicketID string `json:"ticketId"`
					Result   string `json:"result"`
					Code     string `json:"code,omitempty"`
				}{"connection.result", t.ID, result, code}
				if err := write(msg); err != nil {
					return err
				}
			}
			continue
		case <-changed:
		case <-refresh.C:
		}
		now, err := hostSession(ctx, dir, []string{"control"}, nil, nil, readHostLogin)
		if err != nil || now.control == nil || now.Owner != v.Owner || now.control.ComputerID != state.ComputerID || now.control.Token.AccessToken != state.Token.AccessToken {
			return errors.New("account presence changed")
		}
		for key, p := range peers {
			allowed := slices.ContainsFunc(now.grants, func(d accountDevice) bool {
				return d.ID == key && d.Generation == p.generation && d.ClientDeviceID == p.clientID
			})
			_, attached := os.Stat(filepath.Join(p.dir, "attached"))
			if !allowed || p.link.active(ctx) != nil || time.Now().After(p.expires) && attached != nil {
				p.close()
				delete(peers, key)
			}
		}
	}
}

func mountHostTicket(ctx context.Context, dir, runtimeDir, endpoint, wd string, t accountTicket) (accountPeer, error) {
	tmp, err := os.MkdirTemp(runtimeDir, "rcp-")
	if err != nil {
		return accountPeer{}, err
	}
	file := filepath.Join(tmp, "request.json")
	if err = save(file, t); err != nil {
		os.RemoveAll(tmp)
		return accountPeer{}, err
	}
	cfg := rcpTerminalConfig{Role: "daemon", AccountDir: dir, TicketFile: file, Endpoint: endpoint, WorkingDirectory: wd}
	link, err := mountRCP(ctx, ctx, tmp, cfg)
	if err != nil {
		os.RemoveAll(tmp)
		return accountPeer{}, err
	}
	return accountPeer{link: link, generation: t.Generation, clientID: t.ClientDeviceID, ticket: t.ID, dir: tmp, expires: t.ExpiresAt}, nil
}
