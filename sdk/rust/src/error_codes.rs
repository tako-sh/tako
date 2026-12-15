// Code generated from errkit.json by bun run errors. DO NOT EDIT.

/// The machine-readable reason for a classified server rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// The channel stream has a close marker and accepts no more messages.
    ChannelClosed,
    /// Channel params are malformed or fail the channel's params schema.
    ChannelParamsInvalid,
    /// The publisher's build, or the network recipient, does not define the channel.
    ChannelUnknown,
    /// The command or its arguments are malformed; retrying the same request cannot succeed.
    InvalidRequest,
    /// The supplied workflow run ID already belongs to a different workflow or payload.
    RunIdConflict,
    /// A worker write names a run this claim no longer owns (lease reclaimed, cancelled, or finished).
    RunNotOwned,
    /// The run already holds the maximum number or total size of buffered signals; the signal was not stored.
    SignalInboxFull,
    /// The server is draining, overloaded, or a backing store is unreachable; retry later.
    Unavailable,
}

impl ErrorCode {
    pub(crate) const ALL: [Self; 8] = [
        Self::ChannelClosed,
        Self::ChannelParamsInvalid,
        Self::ChannelUnknown,
        Self::InvalidRequest,
        Self::RunIdConflict,
        Self::RunNotOwned,
        Self::SignalInboxFull,
        Self::Unavailable,
    ];

    /// The name carried in the socket reply's code field.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChannelClosed => "channel_closed",
            Self::ChannelParamsInvalid => "channel_params_invalid",
            Self::ChannelUnknown => "channel_unknown",
            Self::InvalidRequest => "invalid_request",
            Self::RunIdConflict => "run_id_conflict",
            Self::RunNotOwned => "run_not_owned",
            Self::SignalInboxFull => "signal_inbox_full",
            Self::Unavailable => "unavailable",
        }
    }
}
