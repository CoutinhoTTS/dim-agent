package main

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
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
	Host           string               `json:"host,omitempty"`
	BindHost       string               `json:"bindHost,omitempty"`
	Port           int                  `json:"port"`
	Security       *tcp.SecurityPolicy  `json:"security,omitempty"`
	CA             string               `json:"ca,omitempty"`
	Cert           string               `json:"cert,omitempty"`
	Key            string               `json:"key,omitempty"`
	ServerName     string               `json:"servername,omitempty"`
	Admission      *tcp.AdmissionPolicy `json:"admission,omitempty"`
	ControlService string               `json:"controlService"`
	Reconnect      *bool                `json:"reconnect,omitempty"`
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

func (h *linkHost) waitForTerminal(ctx context.Context, dir string) (targetInfo, error) {
	if err := h.active(ctx); err != nil {
		return targetInfo{}, err
	}
	if err := h.waitFile(ctx, filepath.Join(dir, "ready"), nil); err != nil {
		return targetInfo{}, err
	}
	var info targetInfo
	if err := load(filepath.Join(dir, "target.json"), &info); err != nil {
		return targetInfo{}, err
	}
	return info, h.active(ctx)
}

func (h *linkHost) waitFile(ctx context.Context, path string, value any) error {
	tick := time.NewTicker(20 * time.Millisecond)
	defer tick.Stop()
	for {
		var err error
		if value == nil {
			_, err = os.Stat(path)
		} else {
			err = load(path, value)
		}
		if !errors.Is(err, os.ErrNotExist) {
			return err
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-h.done:
			return errors.Join(net.ErrClosed, h.err)
		case <-tick.C:
		}
	}
}

func mountLAN(ctx, startup context.Context, dir, name, provider string, link linkConfig, config any) (*linkHost, error) {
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
	link.ControlService = "lanControl"
	isolate := map[string]string{"rutis/sessions": "dim-terminal"}
	file := filepath.Join(tmp, "rutis.json")
	rows := []linkRow{{"terminal", provider, config, isolate}, {"lan", name, link, isolate}}
	if err = save(file, manifest[linkRow]{"dim-lan", map[string]goBinaries{"go": {[]string{sibling("dim-sharing")}}}, rows}); err != nil {
		return nil, err
	}
	run, stop := context.WithCancel(ctx)
	cmd := exec.CommandContext(run, sibling("dim-terminal-transport"), "link", file)
	cmd.Dir = tmp
	if name == "go:link-tcp-listen" {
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
	h := &linkHost{dir: tmp, stop: stop, done: make(chan struct{})}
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

		if state.LastError == "certificate-rejected" || state.LastError == "admission-denied" || state.LastError == "revoked" {
			return nil, fmt.Errorf("%w: %s", errCredential, state.LastError)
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

func writeTLSFiles(dir string, ca, cert []byte, key ed25519.PrivateKey) (linkConfig, error) {
	cfg := linkConfig{
		CA: filepath.Join(dir, "ca.pem"), Cert: filepath.Join(dir, "cert.pem"),
		Key: filepath.Join(dir, "key.pem"), Admission: &tcp.AdmissionPolicy{Mode: "open"},
	}
	private, err := privateKeyPEM(key)
	if err != nil {
		return linkConfig{}, err
	}
	for path, data := range map[string][]byte{cfg.CA: certificatePEM(ca), cfg.Cert: certificatePEM(cert), cfg.Key: private} {
		if err := os.WriteFile(path, data, 0600); err != nil {
			return linkConfig{}, err
		}
	}
	return cfg, nil
}

type lanListener struct {
	entry        *linkHost
	terminal     *linkHost
	dir          string
	terminalPort int
}

func (l *lanListener) close() {
	l.terminal.stop()
	l.entry.close()
	l.terminal.close()
	os.RemoveAll(l.dir)
}

func listenLAN(ctx context.Context, parent, address string, terminalPort int, terminal terminalSessionConfig, id identity) (*lanListener, error) {
	bound, err := net.ResolveTCPAddr("tcp", address)
	if err != nil {
		return nil, err
	}
	bind := "0.0.0.0"
	if bound.IP != nil {
		bind = bound.IP.String()
	}
	server, err := id.certificate()
	if err != nil {
		return nil, err
	}
	ca, err := id.lanIssuer()
	if err != nil {
		return nil, err
	}
	dir, err := os.MkdirTemp(parent, "listener-")
	if err != nil {
		return nil, err
	}
	keep := false
	defer func() {
		if !keep {
			os.RemoveAll(dir)
		}
	}()
	config, err := writeTLSFiles(dir, ca.cert.Raw, server.Certificate[0], server.PrivateKey.(ed25519.PrivateKey))
	if err != nil {
		return nil, err
	}
	config.BindHost = bind
	if terminalPort != 0 {
		config.Port = terminalPort
	} else if bound.Port == 65535 {
		config.Port = 65534
	} else if bound.Port != 0 {
		config.Port = bound.Port + 1
	}
	terminal.Generation = id.generation()
	data, err := mountLAN(ctx, ctx, dir, "go:link-tcp-listen", "go:dim-terminal-sessions", config, terminal)
	if err != nil {
		return nil, err
	}
	addr, err := net.ResolveTCPAddr("tcp", data.bound)
	if err != nil {
		data.close()
		return nil, err
	}
	reg := registrationConfig{
		SettingsDir: terminal.SettingsDir, Generation: terminal.Generation,
		Issuer: ca.cert.Raw, Port: addr.Port, ServerCert: server.Certificate[0],
	}
	cfg := linkConfig{BindHost: bind, Port: bound.Port, Security: &tcp.SecurityPolicy{Mode: "tls", ClientAuth: "none", Cert: config.Cert, Key: config.Key}}
	entry, err := mountLAN(ctx, ctx, dir, "go:link-tcp-listen", "go:dim-lan-registration", cfg, reg)
	if err != nil {
		data.close()
		return nil, err
	}
	keep = true
	return &lanListener{entry, data, dir, addr.Port}, nil
}

func connectLAN(ctx, startup context.Context, dir, address string, cfg terminalSessionConfig, pair *lanPairing) (*linkHost, targetInfo, error) {
	cred, cert := pair.Token, pair.Certificate
	host, portText, err := net.SplitHostPort(address)
	if err != nil {
		return nil, targetInfo{}, err
	}
	port, err := strconv.Atoi(portText)
	if err != nil {
		return nil, targetInfo{}, err
	}
	attempt, err := os.MkdirTemp(dir, ".pair-")
	if err != nil {
		return nil, targetInfo{}, err
	}
	defer os.RemoveAll(attempt)
	request := enrollmentRequest{Operation: "locate"}
	var seed []byte
	if cert == nil {
		seed, err = randomBytes(ed25519.SeedSize)
		if err != nil {
			return nil, targetInfo{}, err
		}
		request.CSR, err = x509.CreateCertificateRequest(rand.Reader, &x509.CertificateRequest{}, ed25519.NewKeyFromSeed(seed))
		if err != nil {
			return nil, targetInfo{}, err
		}
		request.Operation = "enroll"
		request.Secret = cred.secret
	}
	if err = save(filepath.Join(attempt, "request.json"), request); err != nil {
		return nil, targetInfo{}, err
	}
	retry := false
	pin := tcp.ServerPin{Algorithm: "dim-ed25519-sha256-160", Hex: hex.EncodeToString(cred.pin)}
	link := linkConfig{Host: host, Port: port, Reconnect: &retry, Security: &tcp.SecurityPolicy{Mode: "tls", Pin: &pin}}
	entry, err := mountLAN(ctx, startup, attempt, "go:link-tcp-dial", "go:dim-lan-registration", link, registrationConfig{ExchangeDir: attempt})
	if err != nil {
		return nil, targetInfo{}, err
	}
	var reply enrollmentReply
	err = entry.waitFile(startup, filepath.Join(attempt, "reply.json"), &reply)
	entry.close()
	if err != nil {
		return nil, targetInfo{}, err
	}
	if reply.Error == "admission-denied" || reply.Error == "revoked" {
		return nil, targetInfo{}, fmt.Errorf("%w: %s", errCredential, reply.Error)
	}
	if reply.Error != "" {
		return nil, targetInfo{}, fmt.Errorf("LAN registration: %s", reply.Error)
	}
	if reply.Port <= 0 || reply.Port > 65535 {
		return nil, targetInfo{}, errors.New("invalid LAN service port")
	}
	server, err := x509.ParseCertificate(reply.ServerCert)
	if err != nil {
		return nil, targetInfo{}, err
	}
	key, ok := server.PublicKey.(ed25519.PublicKey)
	if !ok || server.IsCA || !bytes.Equal(fingerprint(key), cred.pin) {
		return nil, targetInfo{}, errPinMismatch
	}
	if cert == nil {
		cert = &lanCertificate{Issuer: reply.Issuer, Leaf: reply.Certificate, Seed: seed}
	}
	if err = cert.validate(); err != nil {
		return nil, targetInfo{}, fmt.Errorf("%w: %v", errCredential, err)
	}
	dataConfig, err := writeTLSFiles(attempt, server.Raw, cert.Leaf, ed25519.NewKeyFromSeed(cert.Seed))
	if err != nil {
		return nil, targetInfo{}, err
	}
	dataConfig.Host, dataConfig.Port, dataConfig.ServerName, dataConfig.Reconnect = host, reply.Port, lanServerName(cred.pin), &retry
	cfg.Ready = filepath.Join(attempt, "ready")
	data, err := mountLAN(ctx, startup, dir, "go:link-tcp-dial", "go:dim-terminal-sessions", dataConfig, cfg)
	if err != nil {
		return nil, targetInfo{}, err
	}
	info, err := data.waitForTerminal(startup, attempt)
	if err != nil {
		data.close()
		return nil, targetInfo{}, err
	}
	data.endpoint = cfg.Endpoint
	pair.Certificate = cert
	return data, info, nil
}
