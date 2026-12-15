package internal

import (
	"bufio"
	"context"
	"errors"
	"io"
	"net"
	"time"
)

// SocketRequest exchanges one JSON line with the runtime. Always close on
// cancellation, including while a peer is holding an outstanding request.
// Do not replay a write whose response was lost.
func SocketRequest(ctx context.Context, path string, body []byte, replyLimit int64) ([]byte, error) {
	conn, err := (&net.Dialer{Timeout: 5 * time.Second}).DialContext(ctx, "unix", path)
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	stop := context.AfterFunc(ctx, func() { _ = conn.Close() })
	defer stop()
	if _, err := conn.Write(append(body, '\n')); err != nil {
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		return nil, err
	}
	line, err := bufio.NewReader(io.LimitReader(conn, replyLimit+1)).ReadBytes('\n')
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	if int64(len(line)) > replyLimit {
		return nil, errors.New("tako: socket response too large")
	}
	return line, err
}
