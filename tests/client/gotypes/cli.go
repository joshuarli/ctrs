package main

import (
	"reflect"

	"github.com/moby/moby/api/types/system"
	"github.com/moby/moby/client"
)

// Docker CLI 29.10.0's own types that version and info run templates over:
// cli/command/system's, which it does not export, and cli-plugins'
// manager.Plugin and metadata.Metadata, whose module this generator does
// not take. Each is copied field for field, tags included, from the CLI at
// fdd4b8e, so reflection reads the CLI's layout; cliNames gives each the
// name the CLI's reflection prints.

type Metadata struct {
	SchemaVersion    string         `json:",omitempty"`
	Vendor           string         `json:",omitempty"`
	Version          string         `json:",omitempty"`
	ShortDescription string         `json:",omitempty"`
	URL              string         `json:",omitempty"`
	Hidden           bool           `json:",omitempty"`
	Features         map[string]any `json:",omitempty"`
}

type Plugin struct {
	Metadata

	Name string `json:",omitempty"`
	Path string `json:",omitempty"`

	Err error `json:",omitempty"`

	ShadowedPaths []string `json:",omitempty"`
}

type platformInfo struct {
	Name string `json:"Name,omitempty"`
}

type clientVersion struct {
	Platform          *platformInfo `json:"Platform,omitempty"`
	Version           string        `json:"Version,omitempty"`
	APIVersion        string        `json:"ApiVersion,omitempty"`
	DefaultAPIVersion string        `json:"DefaultAPIVersion,omitempty"`
	GitCommit         string        `json:"GitCommit,omitempty"`
	GoVersion         string        `json:"GoVersion,omitempty"`
	Os                string        `json:"Os,omitempty"`
	Arch              string        `json:"Arch,omitempty"`
	BuildTime         string        `json:"BuildTime,omitempty"`
	Context           string        `json:"Context"`
}

type serverVersion struct {
	Platform      client.PlatformInfo       `json:"Platform"`
	Version       string                    `json:"Version"`
	APIVersion    string                    `json:"ApiVersion"`
	MinAPIVersion string                    `json:"MinAPIVersion,omitempty"`
	Os            string                    `json:"Os"`
	Arch          string                    `json:"Arch"`
	Components    []system.ComponentVersion `json:"Components,omitempty"`

	GitCommit     string `json:"GitCommit,omitempty"`
	GoVersion     string `json:"GoVersion,omitempty"`
	KernelVersion string `json:"KernelVersion,omitempty"`
	Experimental  bool   `json:"Experimental,omitempty"`
	BuildTime     string `json:"BuildTime,omitempty"`
}

type versionInfo struct {
	Client clientVersion
	Server *serverVersion
}

type clientInfo struct {
	Debug bool
	clientVersion
	Plugins  []Plugin
	Warnings []string
}

type dockerInfo struct {
	*system.Info `json:",omitempty"`
	ServerErrors []string `json:",omitempty"`
	UserName     string   `json:"-"`

	ClientInfo   *clientInfo `json:",omitempty"`
	ClientErrors []string    `json:",omitempty"`
}

var cliNames = map[reflect.Type]string{
	reflect.TypeFor[Metadata]():      "metadata.Metadata",
	reflect.TypeFor[Plugin]():        "manager.Plugin",
	reflect.TypeFor[platformInfo]():  "system.platformInfo",
	reflect.TypeFor[clientVersion](): "system.clientVersion",
	reflect.TypeFor[serverVersion](): "system.serverVersion",
	reflect.TypeFor[versionInfo]():   "system.versionInfo",
	reflect.TypeFor[clientInfo]():    "system.clientInfo",
	reflect.TypeFor[dockerInfo]():    "system.dockerInfo",
}

// typeName is the name reflection gives t in the CLI.
func typeName(t reflect.Type) string {
	if name, ok := cliNames[t]; ok {
		return name
	}
	if t.Name() != "" {
		return t.String()
	}
	switch t.Kind() {
	case reflect.Pointer:
		return "*" + typeName(t.Elem())
	case reflect.Slice:
		return "[]" + typeName(t.Elem())
	case reflect.Map:
		return "map[" + typeName(t.Key()) + "]" + typeName(t.Elem())
	}
	return t.String()
}
