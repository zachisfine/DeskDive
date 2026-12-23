//! Local session contracts. The daemon owns grants and physical review stays in control.

pub mod acp;
pub mod ipc;
pub mod lifecycle;
pub mod local_stream;
pub mod server;
pub mod uplink;
pub mod watch;

pub use crate::control::GrantOwner;
pub use crate::host::IPC_PROTOCOL_VERSION;
pub use ipc::{
    DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient, default_ipc_endpoint, spawn_ipc_server,
};
pub use lifecycle::{
    DaemonStatus, InstanceMetadata, RuntimeSettings, RuntimeSettingsPatch, SteerDelivery,
    SteerReceipt, UplinkInfo, UplinkProgressEntry, UplinkProgressPage,
};
pub use server::DaemonServer;
pub use uplink::{
    AgentPermissionDecision, AgentPermissionRequest, JobRef, PromptReceipt, UplinkAdaptor,
    UplinkCapabilities, UplinkEvent,
};
pub use watch::{WatchState, WatchStatus};

/// Short-lived IPC v2 extension. Reject a stale daemon nonce before routing
/// to ExternalHost. Registration is independent of the request connection.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalIpcRequest {
    pub nonce: uuid::Uuid,
    pub request: crate::host::ExternalRequest,
}

impl ExternalIpcRequest {
    pub fn validate(&self, instance: &InstanceMetadata) -> Result<(), crate::host::HostError> {
        if instance.protocol_version != IPC_PROTOCOL_VERSION || self.nonce != instance.nonce {
            return Err(crate::host::HostError::ProtocolMismatch(
                "daemon instance changed".into(),
            ));
        }
        self.request.validate_selectors()
    }
}
