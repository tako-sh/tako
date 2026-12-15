// Code generated from errkit.json by bun run errors. DO NOT EDIT.

package workflow

import "tako.sh/internal"

// Match classified rejections with errors.Is.
var (
	// ErrChannelClosed — The channel stream has a close marker and accepts no more messages.
	ErrChannelClosed = internal.ErrChannelClosed
	// ErrChannelParamsInvalid — Channel params are malformed or fail the channel's params schema.
	ErrChannelParamsInvalid = internal.ErrChannelParamsInvalid
	// ErrChannelUnknown — The publisher's build, or the network recipient, does not define the channel.
	ErrChannelUnknown = internal.ErrChannelUnknown
	// ErrInvalidRequest — The command or its arguments are malformed; retrying the same request cannot succeed.
	ErrInvalidRequest = internal.ErrInvalidRequest
	// ErrRunIDConflict — The supplied workflow run ID already belongs to a different workflow or payload.
	ErrRunIDConflict = internal.ErrRunIDConflict
	// ErrRunNotOwned — A worker write names a run this claim no longer owns (lease reclaimed, cancelled, or finished).
	ErrRunNotOwned = internal.ErrRunNotOwned
	// ErrSignalInboxFull — The run already holds the maximum number or total size of buffered signals; the signal was not stored.
	ErrSignalInboxFull = internal.ErrSignalInboxFull
	// ErrUnavailable — The server is draining, overloaded, or a backing store is unreachable; retry later.
	ErrUnavailable = internal.ErrUnavailable
)

// ServerError is a request the Tako server rejected. Its Code is the
// machine-readable reason, or empty when the server sent none.
type ServerError = internal.ServerError
