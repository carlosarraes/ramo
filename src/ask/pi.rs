//! Ask's view of the shared pi CLI wrapper.
//!
//! The wrapper lives in `ramo_core::pi`. Ask uses `PiTools::None` and
//! `PiSession::Ephemeral` to pass
//! `--no-tools --no-session`.

pub use ramo_core::pi::{
    PI_STDERR_LIMIT, PI_STDOUT_LIMIT, PiCli, PiError as AskError, PiRequest as AskRequest,
    PiSession, PiTools,
};
