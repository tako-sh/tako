package tako

import (
	"io"
	"net"
	"sync"
)

// PostgreSQL drivers need a TCP URL. One loopback listener serves all the
// bindings in this process, forwarding HTTP unchanged to the pinned socket.
var databaseURL = sync.OnceValues(func() (string, error) {
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return "", err
	}
	go serveDatabase(listener, "/run/tako/db.sock")
	return "http://" + listener.Addr().String(), nil
})

func serveDatabase(listener net.Listener, path string) {
	for {
		client, err := listener.Accept()
		if err != nil {
			return
		}
		go func() {
			defer client.Close()
			socket, err := net.Dial("unix", path)
			if err != nil {
				return
			}
			defer socket.Close()
			go func() {
				_, _ = io.Copy(socket, client)
				_ = socket.(*net.UnixConn).CloseWrite()
			}()
			_, _ = io.Copy(client, socket)
		}()
	}
}
