package main

import (
	"context"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"time"

	"github.com/arcships/rutis-network/link/tcp"
)

type linkConfig struct {
	Host           string             `json:"host,omitempty"`
	BindHost       string             `json:"bindHost,omitempty"`
	Port           int                `json:"port"`
	Security       tcp.SecurityPolicy `json:"security"`
	ControlService string             `json:"controlService"`
	Reconnect      *bool              `json:"reconnect,omitempty"`
}
type linkRow struct {
	ID      string            `json:"id"`
	Name    string            `json:"name"`
	Config  any               `json:"config"`
	Isolate map[string]string `json:"isolate"`
}
type linkHost struct {
	endpoint string
	dir      string
	bound    string
	stop     context.CancelFunc
	done     chan struct{}
	err      error
}

func (h *linkHost) close() {
	h.stop()
	<-h.done
	os.RemoveAll(h.dir)
}

var errPinMismatch = errors.New("pin-mismatch")

type rowStatus struct {
	Phase        string `json:"phase"`
	LocalAddress string `json:"localAddress"`
	LastError    string `json:"lastError"`
}

func (h *linkHost) active(ctx context.Context) error {
	select {
	case <-h.done:
		return errors.Join(net.ErrClosed, h.err)
	default:
		return ctx.Err()
	}
}

func (h *linkHost) waitForTerminal(ctx context.Context) (targetInfo, error) {
	deadline, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()
	tick := time.NewTicker(20 * time.Millisecond)
	defer tick.Stop()
	for {
		if _, err := os.Stat(filepath.Join(h.dir, "refused.json")); err == nil {
			return targetInfo{}, errCredential
		}
		if err := h.active(deadline); err != nil {
			return targetInfo{}, err
		}
		if _, err := os.Stat(filepath.Join(h.dir, "ready")); err == nil {
			var info targetInfo
			if err = load(filepath.Join(h.dir, "target.json"), &info); err != nil {
				return targetInfo{}, err
			}
			return info, h.active(deadline)
		}
		select {
		case <-deadline.Done():
			return targetInfo{}, deadline.Err()
		case <-h.done:
			if _, err := os.Stat(filepath.Join(h.dir, "refused.json")); err == nil {
				return targetInfo{}, errCredential
			}
			return targetInfo{}, errors.Join(net.ErrClosed, h.err)
		case <-tick.C:
		}
	}
}

func startLAN(ctx, startup context.Context, dir, address string, cfg terminalSessionConfig, identity *identity, cred credential) (*linkHost, error) {
	host, portText, err := net.SplitHostPort(address)
	if err != nil {
		return nil, err
	}
	port, err := strconv.Atoi(portText)
	if err != nil {
		return nil, err
	}
	tmp, err := os.MkdirTemp(dir, ".lan-")
	if err != nil {
		return nil, err
	}
	keep := false
	defer func() {
		if !keep {
			os.RemoveAll(tmp)
		}
	}()
	link := linkConfig{Port: port, ControlService: "lanControl", Security: tcp.SecurityPolicy{Mode: "tls"}}
	name := "go:link-tcp-dial"
	if identity != nil {
		name = "go:link-tcp-listen"
		cert, err := identity.certificate()
		if err != nil {
			return nil, err
		}
		key, err := x509.MarshalPKCS8PrivateKey(cert.PrivateKey)
		if err != nil {
			return nil, err
		}
		if host == "" {
			host = "0.0.0.0"
		}
		bound, err := net.ResolveIPAddr("ip", host)
		if err != nil {
			return nil, err
		}
		link.BindHost = bound.IP.String()
		link.Security.ClientAuth = "none"
		link.Security.Cert = filepath.Join(tmp, "server.crt")
		link.Security.Key = filepath.Join(tmp, "server.key")
		if err = os.WriteFile(link.Security.Cert, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: cert.Certificate[0]}), 0600); err != nil {
			return nil, err
		}
		if err = os.WriteFile(link.Security.Key, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: key}), 0600); err != nil {
			return nil, err
		}
	} else {
		link.Host = host
		reconnect := false
		link.Reconnect = &reconnect
		link.Security.Pin = &tcp.ServerPin{Algorithm: "dim-ed25519-sha256-160", Hex: hex.EncodeToString(cred.pin)}
		cfg.Ready = filepath.Join(tmp, "ready")
		cfg.PairingFile = filepath.Join(tmp, "pair.json")
		if err = save(cfg.PairingFile, cred); err != nil {
			return nil, err
		}
	}
	isolate := map[string]string{"rutis/sessions": "dim-terminal"}
	file := filepath.Join(tmp, "rutis.json")
	rows := []linkRow{{"terminal", "go:dim-terminal-sessions", cfg, isolate}, {"lan", name, link, isolate}}
	if err = save(file, manifest[linkRow]{"dim-lan", map[string]goBinaries{"go": {[]string{sibling("dim-sharing")}}}, rows}); err != nil {
		return nil, err
	}
	run, stop := context.WithCancel(ctx)
	cmd := exec.CommandContext(run, sibling("dim-terminal-transport"), "link", file)
	cmd.Dir = tmp
	if identity != nil {
		cmd.Stderr = os.Stderr
	}
	output, err := cmd.StdoutPipe()
	if err != nil {
		stop()
		return nil, err
	}
	input, err := cmd.StdinPipe()
	if err != nil {
		stop()
		return nil, err
	}
	cmd.Cancel = input.Close
	cmd.WaitDelay = 3 * time.Second
	if err = cmd.Start(); err != nil {
		stop()
		return nil, err
	}
	h := &linkHost{dir: tmp, endpoint: cfg.Endpoint, stop: stop, done: make(chan struct{})}
	ready := make(chan rowStatus, 1)
	go func() {
		var state rowStatus
		decodeErr := json.NewDecoder(output).Decode(&state)
		ready <- state
		h.err = errors.Join(decodeErr, cmd.Wait())
		close(h.done)
	}()
	deadline, cancel := context.WithTimeout(startup, 15*time.Second)
	defer cancel()
	select {
	case state := <-ready:
		if state.Phase == "listening" || state.Phase == "connected" {
			h.bound = state.LocalAddress
			keep = true
			return h, nil
		}
		stop()
		<-h.done
		if _, err := os.Stat(filepath.Join(h.dir, "refused.json")); err == nil {
			return nil, errCredential
		}
		if state.LastError == "pin-mismatch" {
			return nil, errPinMismatch
		}
		if state.LastError != "" {
			return nil, fmt.Errorf("LAN link: %s", state.LastError)
		}
		return nil, fmt.Errorf("LAN link failed to start: %w", errors.Join(h.err, net.ErrClosed))
	case <-deadline.Done():
		stop()
		<-h.done
		return nil, deadline.Err()
	}
}
