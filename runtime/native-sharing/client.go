package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"

	"golang.org/x/term"
)

func tokenInput() (string, error) {
	fmt.Fprint(os.Stderr, "Sharing token: ")
	if term.IsTerminal(int(os.Stdin.Fd())) {
		bytes, err := term.ReadPassword(int(os.Stdin.Fd()))
		fmt.Fprintln(os.Stderr)
		return string(bytes), err
	}
	var token strings.Builder
	var byteIn [1]byte
	for token.Len() <= 128 {
		_, err := io.ReadFull(os.Stdin, byteIn[:])
		if errors.Is(err, io.EOF) || byteIn[0] == '\n' {
			break
		}
		if err != nil {
			return "", err
		}
		token.WriteByte(byteIn[0])
	}
	return token.String(), nil
}

var errPairingRequired = errors.New("Enter the sharing token shown on the other computer")

type tunnelRequest struct {
	Token    string `json:"token"`
	Remember bool   `json:"remember"`
}
type tunnelReady struct {
	targetInfo
	Endpoint string `json:"endpoint"`
	Identity string `json:"identity"`
	Address  string `json:"address"`
}

func tunnel(ctx context.Context, dir, address string) error {
	input := bufio.NewReader(os.Stdin)
	line, err := input.ReadString('\n')
	if err != nil {
		return err
	}
	var request tunnelRequest
	if err := json.Unmarshal([]byte(line), &request); err != nil {
		return err
	}
	ctx, stop := context.WithCancel(ctx)
	defer stop()
	go func() { _, _ = io.Copy(io.Discard, input); stop() }()
	err = connect(ctx, dir, address, request.Remember, request.Token != "", nil, &request)
	if errors.Is(err, errPairingRequired) || errors.Is(err, errCredential) {
		return json.NewEncoder(os.Stdout).Encode(struct {
			Pairing string `json:"pairing"`
		}{err.Error()})
	}
	return err
}
func connect(ctx context.Context, dir, address string, saveToken, fresh bool, args []string, request *tunnelRequest) error {
	known, err := readKnown(dir)
	if err != nil {
		return err
	}
	confirmed, routes, err := known.destinations(address)
	if err != nil {
		return err
	}
	tmp, err := os.MkdirTemp("", "dim-link-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmp)
	if err = secureDirectory(tmp); err != nil {
		return err
	}
	endpoint := filepath.Join(tmp, "rpc.sock")
	if runtime.GOOS == "windows" {
		suffix, err := randomBytes(24)
		if err != nil {
			return err
		}
		endpoint = `\\.\pipe\dim-link-` + encoding.EncodeToString(suffix)
	}
	ready := filepath.Join(tmp, "ready")
	cfg := terminalSessionConfig{Endpoint: endpoint, Ready: ready}
	var cred credential
	var lan *linkHost
	var info targetInfo
	if !fresh && confirmed != "" {
		cred = known.Devices[confirmed].Token
		lan, info, address, err = dialLAN(ctx, tmp, routes, cfg, cred)
	} else if !fresh {
		for _, pin := range slices.Sorted(maps.Keys(known.Devices)) {
			computer := known.Devices[pin]
			if len(computer.Routes) == 0 {
				continue
			}
			cred = computer.Token
			lan, info, address, err = dialLAN(ctx, tmp, routes, cfg, cred)
			if err == nil || !errors.Is(err, errPinMismatch) {
				break
			}
		}
		if errors.Is(err, errPinMismatch) {
			err = nil
		}
	}
	if err != nil {
		if request == nil && errors.Is(err, errCredential) {
			return fmt.Errorf("reconnect with --pair and the current sharing token: %w", err)
		}
		return err
	}
	if lan == nil {
		var token string
		if request != nil {
			token = request.Token
			if token == "" {
				return errPairingRequired
			}
		} else {
			token, err = tokenInput()
			if err != nil {
				return err
			}
		}
		cred, err = parseCredential(token)
		if err != nil {
			return err
		}
		if confirmed != "" && confirmed != encoding.EncodeToString(cred.pin) {
			routes = routes[:1]
		}
		lan, info, address, err = dialLAN(ctx, tmp, routes, cfg, cred)
		if err != nil {
			return err
		}
	}
	defer lan.close()
	if saveToken {
		if err = remember(dir, address, info.Name, cred); err != nil {
			return err
		}
	}
	id := encoding.EncodeToString(cred.pin)
	if request != nil {
		if err := json.NewEncoder(os.Stdout).Encode(tunnelReady{info, endpoint, id, address}); err != nil {
			return err
		}
		select {
		case <-ctx.Done():
			return nil
		case <-lan.done:
			return lan.err
		}
	}
	cmd := exec.CommandContext(ctx, sibling("dimcode"), args...)
	cmd.Env = append(os.Environ(), "DIMCODE_TERMINAL_PROXY="+endpoint, "DIMCODE_TERMINAL_WORKSPACE="+info.WorkingDirectory, "DIMCODE_TERMINAL_NAME="+info.Name, "DIMCODE_TERMINAL_ID="+id, "DIMCODE_TERMINAL_ADDRESS="+address)
	cmd.Stdin, cmd.Stdout, cmd.Stderr = os.Stdin, os.Stdout, os.Stderr
	return cmd.Run()
}

func dialLAN(ctx context.Context, dir string, routes []string, cfg terminalSessionConfig, cred credential) (*linkHost, targetInfo, string, error) {
	var failures []error
	for _, address := range routes {
		if ctx.Err() != nil {
			return nil, targetInfo{}, "", ctx.Err()
		}
		lan, err := startLAN(ctx, dir, address, cfg, nil, cred)
		if err == nil {
			var info targetInfo
			info, err = lan.waitForTerminal(ctx, cfg.Ready)
			if err == nil {
				return lan, info, address, nil
			}
			lan.close()
		}
		failures = append(failures, err)
	}
	return nil, targetInfo{}, "", errors.Join(failures...)
}
