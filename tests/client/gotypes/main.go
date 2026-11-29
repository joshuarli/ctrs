// Command gotypes writes crates/ctrs/src/docker_client/gotypes.rs: the
// field order, Go names, JSON names, kinds and exported methods of the
// types Docker CLI 29.10.0 runs `--format` templates over, read by
// reflection from the github.com/moby/moby/api and client versions that
// CLI vendors, and from the copies in cli.go of the CLI's own.
//
//	cd tests/client/gotypes && go run . > ../../../crates/ctrs/src/docker_client/gotypes.rs
package main

import (
	"fmt"
	"os"
	"reflect"
	"strings"

	"github.com/moby/moby/api/types/container"
	"github.com/moby/moby/api/types/network"
	"github.com/moby/moby/api/types/system"
	"github.com/moby/moby/api/types/volume"
	"github.com/moby/moby/client"
)

// Types whose printing and JSON are their methods', not their fields'.
var special = map[string]string{
	"time.Time":            "Time",
	"time.Duration":        "Duration",
	"netip.Addr":           "Addr",
	"netip.Prefix":         "Prefix",
	"network.Port":         "Port",
	"network.HardwareAddr": "HardwareAddr",
	"fs.FileMode":          "FileMode",
}

var roots = []struct {
	name string
	t    reflect.Type
}{
	{"CONTAINER_INSPECT", reflect.TypeFor[container.InspectResponse]()},
	{"IMAGE_INSPECT", reflect.TypeFor[client.ImageInspectResult]()},
	{"NETWORK_INSPECT", reflect.TypeFor[network.Inspect]()},
	{"VOLUME", reflect.TypeFor[volume.Volume]()},
	{"SYSTEM_INFO", reflect.TypeFor[system.Info]()},
	{"CONTAINER_INSPECT_PTR", reflect.TypeFor[*container.InspectResponse]()},
	{"SYSTEM_INFO_PTR", reflect.TypeFor[*system.Info]()},
	{"VERSION_INFO", reflect.TypeFor[versionInfo]()},
	{"DOCKER_INFO", reflect.TypeFor[dockerInfo]()},
	{"PLUGIN", reflect.TypeFor[Plugin]()},
}

type gen struct {
	index map[reflect.Type]int
	order []reflect.Type
}

func (g *gen) id(t reflect.Type) int {
	if i, ok := g.index[t]; ok {
		return i
	}
	i := len(g.order)
	g.index[t] = i
	g.order = append(g.order, t)
	if _, ok := special[t.String()]; ok {
		return i
	}
	switch t.Kind() {
	case reflect.Pointer, reflect.Slice, reflect.Array:
		g.id(t.Elem())
	case reflect.Map:
		g.id(t.Key())
		g.id(t.Elem())
	case reflect.Struct:
		for _, f := range fields(t) {
			g.id(f.Type)
		}
	}
	return i
}

func fields(t reflect.Type) []reflect.StructField {
	var out []reflect.StructField
	for i := range t.NumField() {
		if f := t.Field(i); f.IsExported() || f.Anonymous {
			out = append(out, f)
		}
	}
	return out
}

func (g *gen) kind(t reflect.Type) string {
	if s, ok := special[t.String()]; ok {
		return "Kind::Special(Special::" + s + ")"
	}
	switch t.Kind() {
	case reflect.Bool:
		return "Kind::Bool"
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		return "Kind::Int"
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		return "Kind::Uint"
	case reflect.String:
		return "Kind::Str"
	case reflect.Interface:
		return "Kind::Any"
	case reflect.Pointer:
		return fmt.Sprintf("Kind::Ptr(%d)", g.index[t.Elem()])
	case reflect.Slice:
		return fmt.Sprintf("Kind::Slice(%d)", g.index[t.Elem()])
	case reflect.Array:
		return fmt.Sprintf("Kind::Array(%d, %d)", g.index[t.Elem()], t.Len())
	case reflect.Map:
		return fmt.Sprintf("Kind::Map(%d, %d)", g.index[t.Key()], g.index[t.Elem()])
	case reflect.Struct:
		var b strings.Builder
		b.WriteString("Kind::Struct(&[")
		for _, f := range fields(t) {
			tag := f.Tag.Get("json")
			name, opts, _ := strings.Cut(tag, ",")
			if name == "" && !f.Anonymous {
				name = f.Name
			}
			field := fmt.Sprintf("Field::new(%q, %q, %d)", f.Name, name, g.index[f.Type])
			if f.Anonymous && name == "" {
				field = fmt.Sprintf("Field::embedded(%q, %d)", f.Name, g.index[f.Type])
			}
			if tag == "-" {
				field = fmt.Sprintf("Field::new(%q, \"-\", %d).ignored()", f.Name, g.index[f.Type])
				b.WriteString("\n        " + field + ",")
				continue
			}
			for _, o := range strings.Split(opts, ",") {
				switch o {
				case "omitempty":
					field += ".omitempty()"
				case "omitzero":
					field += ".omitzero()"
				case "", "string":
					if o == "string" {
						panic("string option on " + t.String() + "." + f.Name)
					}
				}
			}
			b.WriteString("\n        " + field + ",")
		}
		b.WriteString("\n    ])")
		return b.String()
	}
	panic("unsupported kind " + t.String())
}

// methodSet is the exported methods text/template finds on an addressable
// value of type t: those of *t. A pointer type's methods are its element's.
func methodSet(t reflect.Type) []reflect.Method {
	if t.Kind() == reflect.Interface {
		return nil
	}
	if t.Kind() == reflect.Pointer {
		t = t.Elem()
	}
	pt := reflect.PointerTo(t)
	out := make([]reflect.Method, 0, pt.NumMethod())
	for i := range pt.NumMethod() {
		out = append(out, pt.Method(i))
	}
	return out
}

// methodList writes t's method set, each method marked when only *t has
// it.
func methodList(t reflect.Type) string {
	if t.Kind() == reflect.Pointer {
		t = t.Elem()
	}
	var b strings.Builder
	for _, m := range methodSet(t) {
		var params, results []string
		for j := 1; j < m.Type.NumIn(); j++ {
			params = append(params, fmt.Sprintf("%q", m.Type.In(j).String()))
		}
		for j := range m.Type.NumOut() {
			results = append(results, fmt.Sprintf("%q", m.Type.Out(j).String()))
		}
		method := fmt.Sprintf("Method::new(%q, &[%s], &[%s])", m.Name, strings.Join(params, ", "), strings.Join(results, ", "))
		if _, ok := t.MethodByName(m.Name); !ok {
			method += ".pointer()"
		}
		if m.Type.IsVariadic() {
			panic("variadic method " + t.String() + "." + m.Name)
		}
		b.WriteString("\n        " + method + ",")
	}
	return b.String()
}

func methods(t reflect.Type) string {
	if t.Kind() == reflect.Pointer || t.Kind() == reflect.Interface || len(methodSet(t)) == 0 {
		return ""
	}
	return ".methods(&[" + methodList(t) + "\n    ])"
}

// resultTypes are the types the methods of order return that are not in
// order themselves and have methods of their own.
func resultTypes(order []reflect.Type) []reflect.Type {
	known := map[string]bool{}
	for _, t := range order {
		known[t.String()] = true
	}
	var out []reflect.Type
	for _, t := range order {
		for _, m := range methodSet(t) {
			for j := range m.Type.NumOut() {
				r := m.Type.Out(j)
				if !known[r.String()] && len(methodSet(r)) > 0 {
					known[r.String()] = true
					out = append(out, r)
				}
			}
		}
	}
	return out
}

func main() {
	g := &gen{index: map[reflect.Type]int{}}
	for _, r := range roots {
		g.id(r.t)
	}
	w := os.Stdout
	fmt.Fprintln(w, "//! The types Docker CLI 29.10.0 runs templates over: the Engine API's, from")
	fmt.Fprintln(w, "//! the github.com/moby/moby/api v1.57.0 and client v0.6.3 it vendors, and")
	fmt.Fprintln(w, "//! the CLI's own for `version` and `info`: written by `tests/client/gotypes`")
	fmt.Fprintln(w, "//! (`go run .`); do not edit.")
	fmt.Fprintln(w)
	fmt.Fprintln(w, "use super::gotype::{Field, Kind, Method, Special, Type};")
	fmt.Fprintln(w)
	for _, r := range roots {
		fmt.Fprintf(w, "pub const %s: u16 = %d;\n", r.name, g.index[r.t])
	}
	fmt.Fprintln(w)
	fmt.Fprintf(w, "pub static TYPES: [Type; %d] = [\n", len(g.order))
	for _, t := range g.order {
		fmt.Fprintf(w, "    Type::new(%q, %s)%s,\n", typeName(t), g.kind(t), methods(t))
	}
	fmt.Fprintln(w, "];")
	fmt.Fprintln(w)
	fmt.Fprintln(w, "/// The methods of the types methods return that are not in [`TYPES`].")
	fmt.Fprintln(w, "pub static RESULT_METHODS: &[(&str, &[Method])] = &[")
	for _, t := range resultTypes(g.order) {
		fmt.Fprintf(w, "    (%q, &[%s\n    ]),\n", t.String(), methodList(t))
	}
	fmt.Fprintln(w, "];")
}
