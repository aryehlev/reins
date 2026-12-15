// Command sync copies the protocol's JSON Schemas into the binding (internal/schema/v1), so
// that they can be embedded. Run it with `go generate ./internal/schema` from bindings/go.
package main

import (
	"fmt"
	"os"
	"path/filepath"
)

var files = []string{
	"adapter.schema.json",
	"common.schema.json",
	"config.schema.json",
	"controller.schema.json",
	"events.schema.json",
	"host.schema.json",
	"model.schema.json",
}

func main() {
	// go generate runs in the directory of the package: bindings/go/internal/schema.
	source := filepath.Join("..", "..", "..", "..", "protocol", "schema")
	for _, name := range files {
		data, err := os.ReadFile(filepath.Join(source, name))
		if err != nil {
			fmt.Fprintln(os.Stderr, "sync:", err)
			os.Exit(1)
		}
		if err := os.WriteFile(filepath.Join("v1", name), data, 0o644); err != nil {
			fmt.Fprintln(os.Stderr, "sync:", err)
			os.Exit(1)
		}
	}
}
