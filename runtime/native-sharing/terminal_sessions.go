package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/subtle"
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
	PairingFile      string `json:"pairingFile,omitempty"`
}

type terminalSessions struct {
	row    *rutis.Ctx
	config terminalSessionConfig
}

var terminalSessionRow = rutis.Define(rutis.Plugin[terminalSessionConfig]{
	Name:     "dim-terminal-sessions",
	Provides: rutis.Provides{"rutis/sessions": rutis.MethodsOf[*terminalSessions]()},
	Apply: func(row *rutis.Ctx, cfg terminalSessionConfig) error {
		if cfg.Endpoint == "" || (cfg.SettingsDir == "") == (cfg.PairingFile == "") {
			return errors.New("terminal sessions require a local endpoint and one sharing role")
		}
		row.Provide("rutis/sessions", &terminalSessions{row, cfg})
		return nil
	},
})

func (s *terminalSessions) Open(_ context.Context, far tcp.Far) (tcp.Near, error) {
	cfg := s.config
	var deliver func(context.Context, []byte) error
	ctx, cancel := context.WithCancel(s.row)
	timer := time.AfterFunc(10*time.Second, func() { cancel(); far.Close(tcp.CloseReason{Kind: "timeout"}) })
	if cfg.PairingFile != "" {
		var cred credential
		if err := load(cfg.PairingFile, &cred); err != nil {
			timer.Stop()
			cancel()
			return tcp.Near{}, err
		}
		if err := os.Remove(cfg.PairingFile); err != nil {
			timer.Stop()
			cancel()
			return tcp.Near{}, err
		}
		if err := far.Send(cred.secret); err != nil {
			timer.Stop()
			cancel()
			return tcp.Near{}, err
		}
	}
	return tcp.Near{
		Receive: func(receiving context.Context, frame []byte) error {
			if deliver != nil {
				return deliver(receiving, frame)
			}
			if !timer.Stop() {
				return context.DeadlineExceeded
			}
			var args []string
			if cfg.SettingsDir != "" {
				settings, err := readSettings(cfg.SettingsDir)
				if err != nil {
					return err
				}
				if !settings.Enabled || len(settings.Identity.Secret) != secretSize || subtle.ConstantTimeCompare(frame, settings.Identity.Secret) != 1 {
					deliver = func(context.Context, []byte) error { return errCredential }
					timer.Reset(3 * time.Second)
					return far.Send([]byte("denied"))
				}
				info, err := json.Marshal(targetInfo{settings.Name, cfg.WorkingDirectory})
				if err != nil {
					return err
				}
				if err = far.Send(info); err != nil {
					return err
				}
				args = []string{"serve", cfg.Endpoint}
			} else {
				if bytes.Equal(frame, []byte("denied")) {
					if err := save(filepath.Join(filepath.Dir(cfg.PairingFile), "refused.json"), true); err != nil {
						return err
					}
					return errCredential
				}
				var info targetInfo
				if err := json.Unmarshal(frame, &info); err != nil {
					return err
				}
				if !validName(info.Name) || info.WorkingDirectory == "" {
					return errors.New("invalid target information")
				}
				dir := filepath.Dir(cfg.PairingFile)
				if err := save(filepath.Join(dir, "target.json"), info); err != nil {
					return err
				}
				args = []string{"connect", cfg.Endpoint, cfg.Ready}
			}
			var err error
			deliver, err = s.startPeer(ctx, cancel, far, args...)
			return err
		},
		End: func(_ context.Context, _ tcp.CloseReason) error {
			timer.Stop()
			cancel()
			return nil
		},
	}, nil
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
