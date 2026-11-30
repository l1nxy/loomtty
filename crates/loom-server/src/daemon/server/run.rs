//! `loomtty run`: `RunStart` / `RunQuery` / `RunLogRead` / `RunStop` from
//! control clients.

use loom_protocol::message::*;

use super::{Server, ServerResponse};

impl Server {
    pub(super) fn handle_run(
        &mut self,
        msg: ClientMessage,
        client_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) {
        debug_assert!(matches!(
            msg,
            ClientMessage::RunStart { .. }
                | ClientMessage::RunQuery { .. }
                | ClientMessage::RunLogRead { .. }
                | ClientMessage::RunStop { .. }
        ));
        responses.push(ServerResponse::SendToClient(
            client_id,
            ServerMessage::Error {
                message: "run: not implemented".to_string(),
            },
        ));
    }
}
