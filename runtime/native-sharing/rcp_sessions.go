package main

import (
	"context"
	"errors"

	"github.com/arcships/rutis-network/link/tcp"
	"github.com/arcships/rutis/go/rutis"
)

type rcpTerminalConfig struct {
	Role     string `json:"role"`
	Endpoint string `json:"endpoint"`
	Ready    string `json:"ready,omitempty"`
}

type rcpSessions struct {
	row  *rutis.Ctx
	args []string
}

var rcpSessionRow = rutis.Define(rutis.Plugin[rcpTerminalConfig]{
	Name:     "dim-rcp-sessions",
	Provides: rutis.Provides{"rutis/sessions": rutis.MethodsOf[*rcpSessions]()},
	Apply: func(row *rutis.Ctx, cfg rcpTerminalConfig) error {
		if cfg.Endpoint == "" {
			return errors.New("RCP terminal session requires a local endpoint")
		}
		var args []string
		switch {
		case cfg.Role == "daemon" && cfg.Ready == "":
			args = []string{"serve", cfg.Endpoint}
		case cfg.Role == "client" && cfg.Ready != "":
			args = []string{"connect", cfg.Endpoint, cfg.Ready}
		default:
			return errors.New("invalid RCP terminal role or readiness path")
		}
		row.Provide("rutis/sessions", &rcpSessions{row, args})
		return nil
	},
})

func (s *rcpSessions) Open(_ context.Context, far tcp.Far, options struct {
	MaxMessage int `json:"maxMessage"`
}) (tcp.Near, error) {
	if options.MaxMessage <= 0 {
		return tcp.Near{}, errors.New("missing negotiated RCP message limit")
	}
	ctx, cancel := context.WithCancel(s.row)
	receive, err := startTerminalPeer(s.row, ctx, cancel, far, min(options.MaxMessage, maxFrame), s.args...)
	if err != nil {
		cancel()
		return tcp.Near{}, err
	}
	return tcp.Near{Receive: receive, End: func(context.Context, tcp.CloseReason) error { cancel(); return nil }}, nil
}
