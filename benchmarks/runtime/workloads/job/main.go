// A deterministic release hook. The test controls completion independently
// of both the supervisor and the transient service recording the outcome.
package main

import (
	"os"
	"strconv"
	"time"
)

func main() {
	if len(os.Args) != 2 {
		os.Exit(111)
	}
	code, err := strconv.ParseUint(os.Args[1], 10, 8)
	if err != nil {
		os.Exit(111)
	}
	f, err := os.OpenFile("/run/bench/attempts", os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0600)
	if err != nil {
		os.Exit(111)
	}
	_, err = f.WriteString(os.Args[1] + "\n")
	if closeErr := f.Close(); err != nil || closeErr != nil {
		os.Exit(111)
	}
	for {
		if _, err := os.Stat("/run/bench/release"); err == nil {
			os.Exit(int(code))
		} else if !os.IsNotExist(err) {
			os.Exit(111)
		}
		time.Sleep(10 * time.Millisecond)
	}
}
