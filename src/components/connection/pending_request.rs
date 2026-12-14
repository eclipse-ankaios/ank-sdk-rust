// Copyright (c) 2026 Elektrobit Automotive GmbH
//
// This program and the accompanying materials are made available under the
// terms of the Apache License, Version 2.0 which is available at
// https://www.apache.org/licenses/LICENSE-2.0.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the
// License for the specific language governing permissions and limitations
// under the License.
//
// SPDX-License-Identifier: Apache-2.0

//! This module contains [`PendingRequest`], used by every [`Connection`](super::Connection)
//! implementation to tell the caller of a request that the connection was lost before the reply
//! arrived.

use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

use super::RequestId;
use crate::components::response::{Response, ResponseType};

/// Tracks the request that was sent and whose reply was not yet received. Requests are sent one
/// at a time, so a single ID is enough. If the connection is lost in the meantime, the waiting
/// caller is notified instead of waiting for its timeout.
#[derive(Debug, Clone, Default)]
pub(crate) struct PendingRequest {
    request_id: Arc<Mutex<Option<RequestId>>>,
}

impl PendingRequest {
    /// Marks the request as awaiting its reply.
    pub(crate) fn set(&self, request_id: RequestId) {
        *self.request_id.lock().unwrap_or_else(|_| unreachable!()) = Some(request_id);
    }

    /// Marks the request as no longer awaiting a reply, if it is the pending one.
    pub(crate) fn clear_if(&self, request_id: &str) {
        let mut pending = self.request_id.lock().unwrap_or_else(|_| unreachable!());
        if pending.as_deref() == Some(request_id) {
            *pending = None;
        }
    }

    /// Notifies the caller waiting for the reply, if any, that the connection was interrupted.
    /// The notification is queued after all the replies already received. If the queue is full
    /// it is delivered from a separate task, so that the caller's recovery never waits for the
    /// queue to be drained.
    pub(crate) fn notify_interrupted(&self, response_sender: &mpsc::Sender<Response>) {
        let pending = self
            .request_id
            .lock()
            .unwrap_or_else(|_| unreachable!())
            .take();
        if let Some(id) = pending {
            log::warn!("The connection was interrupted while waiting for the reply to '{id}'.");
            let notification = Response {
                id,
                content: ResponseType::ConnectionInterrupted,
            };
            match response_sender.try_send(notification) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(undelivered)) => {
                    let queue = response_sender.clone();
                    tokio::spawn(async move {
                        queue.send(undelivered).await.unwrap_or_else(|err| {
                            log::error!("Error while sending response: '{err}'");
                        });
                    });
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    log::error!("Error while sending response: the receiver was dropped.");
                }
            }
        }
    }
}

//////////////////////////////////////////////////////////////////////////////
//                 ########  #######    #########  #########                //
//                    ##     ##        ##             ##                    //
//                    ##     #####     #########      ##                    //
//                    ##     ##                ##     ##                    //
//                    ##     #######   #########      ##                    //
//////////////////////////////////////////////////////////////////////////////

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::PendingRequest;
    use crate::components::response::ResponseType;

    const REQUEST_ID: &str = "request_id_1";

    #[tokio::test]
    async fn utest_pending_request_notify_interrupted() {
        let (response_sender, mut response_receiver) = mpsc::channel(1);
        let pending = PendingRequest::default();

        // Nothing is pending.
        pending.notify_interrupted(&response_sender);
        assert!(response_receiver.try_recv().is_err());

        // A reply to another request does not clear the pending one.
        pending.set(REQUEST_ID.to_owned());
        pending.clear_if("another_request");
        pending.notify_interrupted(&response_sender);
        let notification = response_receiver.try_recv().unwrap();
        assert_eq!(notification.id, REQUEST_ID);
        assert_eq!(notification.content, ResponseType::ConnectionInterrupted);

        // The pending request is only notified once, and not after its reply was received.
        pending.notify_interrupted(&response_sender);
        pending.set(REQUEST_ID.to_owned());
        pending.clear_if(REQUEST_ID);
        pending.notify_interrupted(&response_sender);
        assert!(response_receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn utest_pending_request_notify_interrupted_does_not_block_on_full_queue() {
        let (response_sender, mut response_receiver) = mpsc::channel(1);
        let pending = PendingRequest::default();
        response_sender
            .try_send(crate::components::response::Response {
                id: "delayed_reply".to_owned(),
                content: ResponseType::ConnectionInterrupted,
            })
            .unwrap();
        pending.set(REQUEST_ID.to_owned());

        // Returns right away although nobody drains the queue.
        pending.notify_interrupted(&response_sender);

        assert_eq!(response_receiver.recv().await.unwrap().id, "delayed_reply");
        let notification = response_receiver.recv().await.unwrap();
        assert_eq!(notification.id, REQUEST_ID);
        assert_eq!(notification.content, ResponseType::ConnectionInterrupted);
    }
}
