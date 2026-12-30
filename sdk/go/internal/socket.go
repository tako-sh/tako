package internal

import (
	"bufio"
	"context"
	"errors"
	"io"
	"net"
	"time"
)

// SocketRequest exchanges one size-limited JSON line with the runtime.
func SocketRequest(ctx context.Context, path string, body []byte, replyLimit int64) ([]byte, error) {
	var line []byte
	err := SocketExchange(ctx, path, body, func(r io.Reader) error {
		var err error
		line, err = bufio.NewReader(io.LimitReader(r, replyLimit+1)).ReadBytes('\n')
		if int64(len(line)) > replyLimit {
			return errors.New("tako: socket response too large")
		}
		return err
	})
	if err != nil {
		return nil, err
	}
	return line, nil
}

// SocketExchange writes one command and lets the caller decode the reply.
// Close on cancellation and never replay a write whose response was lost.
func SocketExchange(ctx context.Context, path string, body []byte, read func(io.Reader) error) error {
	conn, err := (&net.Dialer{Timeout: 5 * time.Second}).DialContext(ctx, "unix", path)
	if err != nil {
		return err
	}
	defer conn.Close()
	stop := context.AfterFunc(ctx, func() { _ = conn.Close() })
	defer stop()
	if _, err = conn.Write(append(body, '\n')); err == nil {
		err = read(conn)
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	return err
}
