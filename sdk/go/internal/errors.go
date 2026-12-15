package internal

import "errors"

// Rejections a Tako app may need to branch on. Match them with errors.Is: a
// *ServerError whose Code names one of them reports true. Rejections without
// a code match none of them.
var (
	ErrRunNotOwned          = errors.New("tako: run is no longer owned by this worker")
	ErrRunIDConflict        = errors.New("tako: workflow run ID belongs to a different workflow or payload")
	ErrInvalidRequest       = errors.New("tako: invalid request")
	ErrChannelUnknown       = errors.New("tako: channel is not defined")
	ErrChannelParamsInvalid = errors.New("tako: invalid channel params")
	ErrChannelClosed        = errors.New("tako: channel stream is closed")
	ErrSignalInboxFull      = errors.New("tako: workflow run signal inbox is full")
	ErrUnavailable          = errors.New("tako: server unavailable")
)

// ServerError is a request the Tako server rejected.
type ServerError struct {
	// Code is the machine-readable reason, or empty when the server sent none.
	Code string
	// Message is the server's free-text diagnostic.
	Message string
}

func (e *ServerError) Error() string { return "tako: " + e.Message }

// Is reports whether target is the sentinel error for e.Code.
func (e *ServerError) Is(target error) bool {
	sentinel, ok := errorCodes[e.Code]
	return ok && sentinel == target
}
