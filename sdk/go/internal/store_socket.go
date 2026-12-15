package internal

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"time"
)

func publishStoreInvalidation(ctx context.Context, name string, params json.RawMessage) error {
	socketPath, app := os.Getenv("TAKO_INTERNAL_SOCKET"), os.Getenv("TAKO_APP_NAME")
	if socketPath == "" || app == "" {
		if err := ComposeSDKError(false); err != nil {
			return err
		}
		return errors.New("tako: store invalidation requires TAKO_INTERNAL_SOCKET and TAKO_APP_NAME")
	}
	command := struct {
		Command string `json:"command"`
		App     string `json:"app"`
		Channel string `json:"channel"`
		Build   string `json:"build,omitempty"`
		Payload struct {
			Type        string          `json:"type"`
			Data        struct{}        `json:"data"`
			ScopeParams json.RawMessage `json:"scopeParams"`
		} `json:"payload"`
	}{Command: "channel_publish", App: app, Channel: storeChannelPrefix + name, Build: os.Getenv("TAKO_BUILD")}
	command.Payload.Type = "tako.store.invalidate"
	command.Payload.ScopeParams = params
	body, err := json.Marshal(command)
	if err != nil {
		return fmt.Errorf("tako: encode store invalidation: %w", err)
	}
	if len(body) > maxInternalBodyBytes {
		return errors.New("tako: store invalidation is too large")
	}
	// Bound calls even without a caller deadline and honor cancellation during
	// reads and writes, not just while connecting. Publication is attempted once.
	ctx, cancel := context.WithTimeout(ctx, 30*time.Second)
	defer cancel()
	line, err := SocketRequest(ctx, socketPath, body, maxInternalBodyBytes)
	if err != nil {
		return fmt.Errorf("tako: store invalidation: %w", err)
	}
	var response struct {
		Status string `json:"status"`
		Code   string `json:"code"`
	}
	if err := json.Unmarshal(line, &response); err != nil {
		return errors.New("tako: invalid store invalidation response")
	}
	if response.Status != "ok" {
		// The socket's private diagnostic may contain backend details. Keep the
		// public error stable and safe for application error responses.
		return &ServerError{Code: response.Code, Message: "store invalidation failed"}
	}
	return nil
}
