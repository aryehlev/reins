// Command inidump parses the INI file named by its argument and writes it in canonical form to
// standard output. A document that does not parse is reported on standard output as
// "error: line N: message" with exit status 1; a file that cannot be read exits with 2.
package main

import (
	"fmt"
	"os"

	"example.com/ini/ini"
)

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: inidump FILE")
		os.Exit(2)
	}
	data, err := os.ReadFile(os.Args[1])
	if err != nil {
		fmt.Fprintln(os.Stderr, "inidump:", err)
		os.Exit(2)
	}
	file, err := ini.Parse(data)
	if err != nil {
		fmt.Println("error:", err)
		os.Exit(1)
	}
	fmt.Print(file.Dump())
}
