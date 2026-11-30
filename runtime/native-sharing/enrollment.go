package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"time"

	"github.com/arcships/rutis-network/link/tcp"
	"github.com/arcships/rutis/go/rutis"
)

type registrationConfig struct {
	Issuer      []byte `json:"issuer,omitempty"`
	SettingsDir string `json:"settingsDir,omitempty"`
	Generation  string `json:"generation,omitempty"`
	Port        int    `json:"port,omitempty"`
	ServerCert  []byte `json:"serverCert,omitempty"`
	ExchangeDir string `json:"exchangeDir,omitempty"`
}

func (i identity) generation() string {
	sum := sha256.Sum256(i.Secret)
	return hex.EncodeToString(sum[:])
}

type registrationSessions struct {
	row context.Context
	cfg registrationConfig
}

var registrationRow = rutis.Define(rutis.Plugin[registrationConfig]{
	Name:     "dim-lan-registration",
	Provides: rutis.Provides{"rutis/sessions": rutis.MethodsOf[*registrationSessions]()},
	Apply: func(row *rutis.Ctx, cfg registrationConfig) error {
		if (cfg.ExchangeDir == "") == (cfg.SettingsDir == "") {
			return errors.New("registration requires one sharing role")
		}
		row.Provide("rutis/sessions", &registrationSessions{row, cfg})
		return nil
	},
})

func (s *registrationSessions) Open(_ context.Context, far tcp.Far) (tcp.Near, error) {
	cfg := s.cfg
	var outbound []byte
	if cfg.ExchangeDir != "" {
		var request enrollmentRequest
		file := filepath.Join(cfg.ExchangeDir, "request.json")
		if err := load(file, &request); err != nil {
			return tcp.Near{}, err
		}
		if err := os.Remove(file); err != nil {
			return tcp.Near{}, err
		}
		var err error
		outbound, err = json.Marshal(request)
		if err != nil {
			return tcp.Near{}, err
		}
	}
	deadline, cancel := context.WithTimeout(s.row, 10*time.Second)
	stop := context.AfterFunc(deadline, func() { far.Close(tcp.CloseReason{Kind: "timeout"}) })
	release := func() { stop(); cancel() }
	if outbound != nil {
		if err := far.Send(outbound); err != nil {
			release()
			return tcp.Near{}, err
		}
	}
	received := false
	return tcp.Near{Receive: func(_ context.Context, frame []byte) error {
		if received || len(frame) > 8192 {
			return errors.New("admission-malformed")
		}
		received = true
		if cfg.ExchangeDir != "" {
			var reply enrollmentReply
			if err := json.Unmarshal(frame, &reply); err != nil {
				return err
			}
			return save(filepath.Join(cfg.ExchangeDir, "reply.json"), reply)
		}
		var request enrollmentRequest
		var reply enrollmentReply
		st, err := readSettings(cfg.SettingsDir)
		if err != nil {
			return err
		}
		reply.Error = st.admissionError(cfg.Generation)
		switch {
		case reply.Error != "":
		case json.Unmarshal(frame, &request) != nil:
			reply.Error = "admission-malformed"
		case request.Operation == "locate" && len(request.CSR) == 0 && len(request.Secret) == 0:
		case request.Operation == "enroll":
			reply, err = st.Identity.enroll(request, cfg.Issuer)
			if err != nil {
				return err
			}
		default:
			reply.Error = "admission-malformed"
		}
		if reply.Error == "" {
			reply.Port = cfg.Port
			reply.ServerCert = cfg.ServerCert
			reply.Issuer = cfg.Issuer
		}
		wire, err := json.Marshal(reply)
		if err != nil {
			return err
		}
		return far.Send(wire)
	}, End: func(context.Context, tcp.CloseReason) error { release(); return nil }}, nil
}
