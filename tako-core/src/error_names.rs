// Code generated from errkit.json by bun run errors. DO NOT EDIT.

impl crate::ErrorCode {
    /// The name carried in the socket reply's code field.
    pub const fn name(self) -> &'static str {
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
