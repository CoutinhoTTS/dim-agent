package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"time"

	"github.com/arcships/rutis-network/link/tcp"
	"github.com/arcships/rutis/go/rutis"
)

type terminalSessionConfig struct {
	Ready            string `json:"ready,omitempty"`
	Endpoint         string `json:"endpoint"`
	SettingsDir      string `json:"settingsDir,omitempty"`
	WorkingDirectory string `json:"workingDirectory,omitempty"`
	Generation       string `json:"generation,omitempty"`
}

type terminalSessions struct {
	row    *rutis.Ctx
	config terminalSessionConfig
}

var terminalSessionRow = rutis.Define(rutis.Plugin[terminalSessionConfig]{
	Name:     "dim-terminal-sessions",
	Provides: rutis.Provides{"rutis/sessions": rutis.MethodsOf[*terminalSessions]()},
	Apply: func(row *rutis.Ctx, cfg terminalSessionConfig) error {
		if cfg.Endpoint == "" || (cfg.SettingsDir == "") == (cfg.Ready == "") {
			return errors.New("terminal sessions require a local endpoint and one sharing role")
		}
		row.Provide("rutis/sessions", &terminalSessions{row, cfg})
		return nil
	},
})

func (s *terminalSessions) Open(_ context.Context, far tcp.Far) (tcp.Near, error) {
	cfg := s.config
	ctx, cancel := context.WithCancel(s.row)
	var deliver func(context.Context, []byte) error
	if cfg.SettingsDir != "" {
		st, err := readSettings(cfg.SettingsDir)
		if err != nil {
			cancel()
			return tcp.Near{}, err
		}
		if !st.Enabled || st.Identity.generation() != cfg.Generation {
			cancel()
			return tcp.Near{}, errors.New("revoked")
		}
		info, err := json.Marshal(targetInfo{st.Name, cfg.WorkingDirectory})
		if err == nil {
			err = far.Send(info)
		}
		if err == nil {
			deliver, err = s.startPeer(ctx, cancel, far, "serve", cfg.Endpoint)
		}
		if err != nil {
			cancel()
			return tcp.Near{}, err
		}
	}
	return tcp.Near{Receive: func(receiving context.Context, frame []byte) error {
		if deliver != nil {
			return deliver(receiving, frame)
		}
		var info targetInfo
		if err := json.Unmarshal(frame, &info); err != nil {
			return err
		}
		if !validName(info.Name) || info.WorkingDirectory == "" {
			return errors.New("invalid target information")
		}
		if err := save(filepath.Join(filepath.Dir(cfg.Ready), "target.json"), info); err != nil {
			return err
		}
		var err error
		deliver, err = s.startPeer(ctx, cancel, far, "connect", cfg.Endpoint, cfg.Ready)
		return err
	}, End: func(context.Context, tcp.CloseReason) error { cancel(); return nil }}, nil
}

func (s *terminalSessions) startPeer(ctx context.Context, cancel context.CancelFunc, far tcp.Far, args ...string) (func(context.Context, []byte) error, error) {
	cmd := exec.CommandContext(ctx, sibling("dim-terminal-transport"), args...)
	cmd.Stderr = os.Stderr
	input, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	output, err := cmd.StdoutPipe()
	if err != nil {
		input.Close()
		return nil, err
	}
	if err = cmd.Start(); err != nil {
		input.Close()
		output.Close()
		return nil, err
	}
	s.row.Go(func(context.Context) error {
		scanner := bufio.NewScanner(output)
		scanner.Buffer(make([]byte, 8192), maxFrame+1)
		for scanner.Scan() {
			if err := far.Send(scanner.Bytes()); err != nil {
				break
			}
		}
		cancel()
		input.Close()
		output.Close()
		far.Close(tcp.CloseReason{Kind: "done"})
		_ = cmd.Wait()
		return nil
	})
	return func(_ context.Context, frame []byte) error {
		if bytes.IndexByte(frame, '\n') >= 0 {
			return errors.New("invalid rutis frame")
		}
		timeout := time.AfterFunc(10*time.Second, cancel)
		_, err := input.Write(append(frame, '\n'))
		timeout.Stop()
		return err
	}, nil
}

const maxFrame = 16 << 20

type targetInfo struct {
	Name             string `json:"name"`
	WorkingDirectory string `json:"workingDirectory"`
}
