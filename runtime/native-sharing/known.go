package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"maps"
	"net"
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

type savedComputer struct {
	Name      string     `json:"name"`
	Token     credential `json:"token"`
	Routes    []route    `json:"routes"`
	Preferred string     `json:"preferred,omitempty"`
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

type legacyRouteOwners map[string]string

func (owners *legacyRouteOwners) UnmarshalJSON(data []byte) error {
	decoder := json.NewDecoder(bytes.NewReader(data))
	if token, err := decoder.Token(); err != nil || token != json.Delim('{') || *owners != nil {
		return errors.New("invalid remembered addresses")
	}
	*owners = make(legacyRouteOwners)
	for decoder.More() {
		key, err := decoder.Token()
		if err != nil {
			return err
		}
		endpoint := key.(string)
		var pin string
		if err := decoder.Decode(&pin); err != nil {
			return err
		}
		if previous, exists := (*owners)[endpoint]; exists && previous != pin {
			return errors.New("ambiguous remembered address")
		}
		(*owners)[endpoint] = pin
	}
	return nil
}

func readKnown(dir string) (known, error) {
	k := known{Version: 2, Devices: map[string]savedComputer{}, Manual: []manualRoute{}}
	var disk struct {
		Version json.RawMessage          `json:"version"`
		Devices map[string]savedComputer `json:"devices"`
		Manual  []manualRoute            `json:"manual"`
		Tokens  map[string]struct {
			Name  string     `json:"name"`
			Token credential `json:"token"`
		} `json:"tokens"`
		Routes legacyRouteOwners `json:"routes"`
	}
	err := load(filepath.Join(dir, "known.json"), &disk)
	if errors.Is(err, os.ErrNotExist) {
		return k, nil
	}
	if err != nil {
		return k, err
	}
	switch string(disk.Version) {
	case "":
		if disk.Tokens == nil || disk.Routes == nil || disk.Devices != nil {
			return k, errors.New("invalid remembered computers")
		}
		for pin, c := range disk.Tokens {
			k.Devices[pin] = savedComputer{Name: c.Name, Token: c.Token}
		}
		for _, endpoint := range slices.Sorted(maps.Keys(disk.Routes)) {
			pin := disk.Routes[endpoint]
			c, ok := k.Devices[pin]
			if !ok {
				return k, errors.New("remembered address has no device identity")
			}
			c.Routes = append(c.Routes, route{"lan", endpoint})
			k.Devices[pin] = c
		}
	case "2":
		if disk.Devices == nil || disk.Tokens != nil || disk.Routes != nil {
			return k, errors.New("invalid remembered devices")
		}
		k.Devices, k.Manual = disk.Devices, disk.Manual
	default:
		return k, errors.New("unsupported remembered computers version")
	}
	owners := make(map[route]string)
	for pin, c := range k.Devices {
		if len(c.Token.pin) == 0 || pin != encoding.EncodeToString(c.Token.pin) || !validName(c.Name) {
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

func (c savedComputer) lanEndpoints() []string {
	var endpoints []string
	for _, r := range c.Routes {
		if r.Type == "lan" {
			endpoints = append(endpoints, r.Endpoint)
		}
	}
	return endpoints
}

func (k known) destinations(target string) (string, []string, error) {
	endpoint := target
	if _, _, err := net.SplitHostPort(endpoint); err != nil {
		endpoint = net.JoinHostPort(strings.Trim(endpoint, "[]"), "7443")
	}
	if pin := k.owner(route{"lan", endpoint}); pin != "" {
		routes := k.Devices[pin].lanEndpoints()
		return pin, append([]string{endpoint}, slices.DeleteFunc(routes, func(s string) bool { return s == endpoint })...), nil
	}
	var pin string
	for id, c := range k.Devices {
		if c.Name == target {
			if pin != "" {
				return "", nil, errors.New("multiple saved computers have this name; enter an address")
			}
			pin = id
		}
	}
	if pin == "" {
		return "", []string{endpoint}, nil
	}
	endpoints := k.Devices[pin].lanEndpoints()
	if len(endpoints) == 0 {
		return "", nil, errors.New("no available address for this computer")
	}
	return pin, endpoints, nil
}

func remember(dir, address, name string, cred credential) error {
	lock := flock.New(filepath.Join(dir, "known.lock"))
	if err := lock.Lock(); err != nil {
		return err
	}
	defer lock.Unlock()
	k, err := readKnown(dir)
	if err != nil {
		return err
	}
	r := route{"lan", address}
	pin := encoding.EncodeToString(cred.pin)
	if previous := k.owner(r); previous != "" && previous != pin {
		c := k.Devices[previous]
		c.Routes = slices.DeleteFunc(c.Routes, func(other route) bool { return other == r })
		k.Devices[previous] = c
	}
	c := k.Devices[pin]
	c.Name, c.Token, c.Preferred = name, cred, r.Type
	c.Routes = append([]route{r}, slices.DeleteFunc(c.Routes, func(other route) bool { return other == r })...)
	k.Devices[pin] = c
	return save(filepath.Join(dir, "known.json"), k)
}
