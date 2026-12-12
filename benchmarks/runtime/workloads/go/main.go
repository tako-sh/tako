// Tiny HTTP workload shared by native, OCI and Compose benchmarks.
package main

import (
	"context"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"os"
	"os/signal"
	"sync"
	"syscall"
	"time"
)

func main() {
	stop := make(chan os.Signal, 1)
	signal.Notify(stop, syscall.SIGTERM, os.Interrupt)
	network, addr := "unix", os.Getenv("LISTEN_UNIX")
	if addr == "" {
		port := os.Getenv("PORT")
		if port == "" {
			port = "3000"
		}
		network, addr = "tcp4", net.JoinHostPort(os.Getenv("HOST"), port)
	}
	listener, err := net.Listen(network, addr)
	if err != nil {
		log.Fatal(err)
	}
	var first sync.Once
	upstream := os.Getenv("UPSTREAM_URL")
	client := http.Client{Timeout: 2 * time.Second}
	handler := func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodGet {
			first.Do(func() { fmt.Printf("{\"first_request_ns\":%d}\n", time.Now().UnixNano()) })
		}
		// The Compose front end exercises DNS and connectivity to a private peer.
		if upstream != "" {
			resp, err := client.Get(upstream)
			if err != nil {
				http.Error(w, err.Error(), http.StatusBadGateway)
				return
			}
			defer resp.Body.Close()
			w.WriteHeader(resp.StatusCode)
			io.Copy(w, resp.Body)
			return
		}
		w.Header().Set("Content-Type", "text/plain")
		io.WriteString(w, "ok")
	}
	server := http.Server{Handler: http.HandlerFunc(handler), ReadHeaderTimeout: 5 * time.Second}
	fmt.Printf("{\"ready_ns\":%d,\"pid\":%d}\n", time.Now().UnixNano(), os.Getpid())
	go func() {
		if err := server.Serve(listener); err != http.ErrServerClosed {
			log.Fatal(err)
		}
	}()
	<-stop
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := server.Shutdown(ctx); err != nil {
		log.Fatal(err)
	}
}
