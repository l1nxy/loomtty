//! Peer mailboxes (`loomtty peer`): `PeerSend` / `PeerRecv` / `PeerList` /
//! `PeerLog` from control clients.

use loom_protocol::message::*;

use super::{Server, ServerResponse};

impl Server {
    pub(super) fn handle_peer(
        &mut self,
        msg: ClientMessage,
        client_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) {
        let _ = msg;
        responses.push(ServerResponse::SendToClient(
            client_id,
            ServerMessage::Error {
                message: "peer: not implemented".to_string(),
            },
        ));
    }
}
