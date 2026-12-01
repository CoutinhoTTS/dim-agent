package main

import (
	"bytes"
	"errors"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/gofrs/flock"
)

type route struct {
	Type     string `json:"type"`
	Endpoint string `json:"endpoint"`
}

type lanPairing struct {
	Credential  credential      `json:"credential"`
	Input       *pairInput      `json:"-"`
	Certificate *lanCertificate `json:"certificate,omitempty"`
}

type savedComputer struct {
	lanPairing
	Name      string  `json:"name"`
	Routes    []route `json:"routes"`
	Preferred string  `json:"preferred,omitempty"`
}

type manualRoute struct {
	route
	Name string `json:"name"`
}

type known struct {
	Version int                      `json:"version"`
	Devices map[string]savedComputer `json:"devices"`
	Manual  []manualRoute            `json:"manual"`
}

func readKnown(dir string) (known, error) {
	lock := flock.New(filepath.Join(dir, "known.lock"))
	if err := lock.Lock(); err != nil {
		return known{}, err
	}
	defer lock.Unlock()
	return loadKnown(dir)
}
func loadKnown(dir string) (known, error) {
	var k known
	if err := os.Remove(filepath.Join(dir, "known.json")); err != nil && !errors.Is(err, os.ErrNotExist) {
		return k, err
	}
	err := load(filepath.Join(dir, "devices.json"), &k)
	if errors.Is(err, os.ErrNotExist) {
		return known{Version: 3, Devices: map[string]savedComputer{}, Manual: []manualRoute{}}, nil
	}
	if err != nil {
		return k, err
	}
	if k.Version == 2 {
		if err := os.Remove(filepath.Join(dir, "devices.json")); err != nil {
			return k, err
		}
		return known{Version: 3, Devices: map[string]savedComputer{}, Manual: []manualRoute{}}, nil
	}
	if k.Version != 3 {
		return k, errors.New("unsupported remembered computers version")
	}
	if k.Devices == nil {
		return k, errors.New("invalid remembered devices")
	}
	owners := make(map[route]string)
	for pin, c := range k.Devices {
		if len(c.Credential.Pin) != pinSize || len(c.Credential.Secret) != secretSize || pin != encoding.EncodeToString(c.Credential.Pin) || !validName(c.Name) {
			return k, errors.New("invalid remembered device identity")
		}
		for _, r := range c.Routes {
			if r.Type == "" || r.Endpoint == "" || owners[r] != "" {
				return k, errors.New("invalid or ambiguous remembered route")
			}
			owners[r] = pin
		}
	}
	return k, nil
}

func (k known) owner(r route) string {
	for pin, c := range k.Devices {
		if slices.Contains(c.Routes, r) {
			return pin
		}
	}
	return ""
}

const tailnetPort = "7445"

func (r route) address() string {
	if r.Type == "tailscale" {
		return "tailscale://" + r.Endpoint
	}
	return r.Endpoint
}

func (r route) supported() bool { return r.Type == "lan" || r.Type == "tailscale" }

func (c savedComputer) startingWith(r route) []route {
	routes := []route{r}
	for _, other := range c.Routes {
		if other.Type == r.Type && other != r {
			routes = append(routes, other)
		}
	}
	for _, other := range c.Routes {
		if other.Type != r.Type {
			routes = append(routes, other)
		}
	}
	return routes
}

func (k known) destinations(target string) (string, []route, error) {
	explicit := strings.Contains(target, "://")
	kind, endpoint := "lan", target
	if explicit {
		kind, endpoint, _ = strings.Cut(target, "://")
	}
	r := route{kind, endpoint}
	if !r.supported() || endpoint == "" || strings.ContainsAny(endpoint, "/?#") {
		return "", nil, errors.New("enter a LAN address or tailscale://node")
	}
	if kind == "tailscale" {
		host, _, err := net.SplitHostPort(endpoint)
		if err != nil {
			host = strings.Trim(endpoint, "[]")
		}
		if ip, err := netip.ParseAddr(host); err == nil && ip.Unmap().Is6() {
			return "", nil, errors.New("for an IPv6 Tailscale node, enter its MagicDNS name")
		}
	}
	if kind == "lan" {
		if _, _, err := net.SplitHostPort(endpoint); err != nil {
			r.Endpoint = net.JoinHostPort(strings.Trim(endpoint, "[]"), "7443")
		}
	}
	if pin := k.owner(r); pin != "" {
		routes := k.Devices[pin].startingWith(r)
		return pin, slices.DeleteFunc(routes, func(r route) bool { return !r.supported() }), nil
	}
	var pin string
	var routes []route
	if !explicit {
		for id, c := range k.Devices {
			if c.Name != target {
				continue
			}
			for _, other := range c.Routes {
				if !other.supported() {
					continue
				}
				if pin != "" && pin != id {
					return "", nil, errors.New("multiple saved computers have this name; enter an address")
				}
				pin = id
				routes = append(routes, other)
			}
		}
	}
	if pin != "" {
		return pin, routes, nil
	}
	return "", []route{r}, nil
}

func editKnown(dir string, edit func(*known) error) error {
	lock := flock.New(filepath.Join(dir, "known.lock"))
	if err := lock.Lock(); err != nil {
		return err
	}
	defer lock.Unlock()
	k, err := loadKnown(dir)
	if err != nil {
		return err
	}
	if err := edit(&k); err != nil {
		return err
	}
	return writeJSON(filepath.Join(dir, "devices.json"), k, replaceDurably)
}

func forget(dir, target string) error {
	return editKnown(dir, func(k *known) error {
		pin, byID := strings.CutPrefix(target, "id://")
		if !byID {
			var err error
			pin, _, err = k.destinations(target)
			if err != nil {
				return err
			}
		}
		if _, ok := k.Devices[pin]; !ok {
			return errors.New("no remembered computer matches this target")
		}
		delete(k.Devices, pin)
		return nil
	})
}

func (before known) remember(dir string, r route, name string, pair lanPairing) error {
	return editKnown(dir, func(k *known) error {
		pin := encoding.EncodeToString(pair.Credential.Pin)
		c, exists := k.Devices[pin]
		if _, remembered := before.Devices[pin]; remembered && !exists {
			return errors.New("this pairing was forgotten while connecting")
		}
		if owner := k.owner(r); owner != "" && owner != pin {
			return errors.New("this address belongs to another remembered computer; forget the old pairing before replacing it")
		}
		if pair.Certificate == nil && bytes.Equal(c.Credential.Secret, pair.Credential.Secret) {
			pair.Certificate = c.Certificate
		}
		c.Name, c.Preferred, c.lanPairing = name, r.Type, pair
		c.Routes = c.startingWith(r)
		k.Devices[pin] = c
		return nil
	})
}
