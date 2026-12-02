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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ankaios_sdk::{Ankaios, AnkaiosError, LogResponse, LogsRequest, Workload};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use tokio::time::{sleep, timeout};

use crate::common::grpc_config;

/// A TCP proxy in front of the Ankaios server, which allows to interrupt the connections of the
/// SDK on demand while the server keeps running. New connections are accepted all the time, so
/// the SDK can reconnect afterwards. It can also hold back the server's answers, so a request
/// stays unanswered until the connection is interrupted.
struct InterruptibleProxy {
    address: String,
    connections: Arc<Mutex<Vec<AbortHandle>>>,
    hold_answers: Arc<AtomicBool>,
}

impl InterruptibleProxy {
    async fn start(server_address: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind the proxy");
        let address = listener.local_addr().expect("No proxy address").to_string();
        let connections = Arc::new(Mutex::new(Vec::<AbortHandle>::new()));

        let hold_answers = Arc::new(AtomicBool::new(false));

        let tracked_connections = Arc::clone(&connections);
        let held_answers = Arc::clone(&hold_answers);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server_address = server_address.clone();
                let hold_answers = Arc::clone(&held_answers);
                let handle = tokio::spawn(async move {
                    if let Ok(server) = TcpStream::connect(server_address).await {
                        let (mut client_read, mut client_write) = client.into_split();
                        let (mut server_read, mut server_write) = server.into_split();
                        let to_server = tokio::io::copy(&mut client_read, &mut server_write);
                        let to_client = async {
                            let mut buffer = [0u8; 8192];
                            loop {
                                let read = server_read.read(&mut buffer).await?;
                                if read == 0 {
                                    return std::io::Result::Ok(());
                                }
                                while hold_answers.load(Ordering::SeqCst) {
                                    sleep(Duration::from_millis(50)).await;
                                }
                                client_write.write_all(&buffer[..read]).await?;
                            }
                        };
                        let _ = tokio::join!(to_server, to_client);
                    }
                })
                .abort_handle();
                tracked_connections.lock().unwrap().push(handle);
            }
        });

        Self {
            address,
            connections,
            hold_answers,
        }
    }

    fn set_hold_answers(&self, hold: bool) {
        self.hold_answers.store(hold, Ordering::SeqCst);
    }

    /// Drops all the connections that go through the proxy.
    fn interrupt(&self) {
        for connection in self.connections.lock().unwrap().drain(..) {
            connection.abort();
        }
    }
}

/// Interrupts the gRPC stream while a log and an event campaign are active and checks that the
/// campaigns are closed, while the SDK reconnects and keeps working. Works only with TCP.
pub async fn run(server_url: &str, agent_name: &str) {
    let server_address = server_url
        .strip_prefix("http://")
        .expect("This example needs a plaintext TCP server URL");
    let proxy = InterruptibleProxy::start(server_address.to_owned()).await;

    let mut ank = Ankaios::builder()
        .command_interface(grpc_config(&format!("http://{}", proxy.address)))
        .connect()
        .await
        .expect("Failed to initialize");

    let workload = Workload::builder()
        .workload_name("ticker")
        .agent_name(agent_name)
        .runtime("podman")
        .restart_policy("NEVER")
        .runtime_config("image: ghcr.io/eclipse-ankaios/tests/alpine:latest\ncommandOptions: [ \"--entrypoint\", \"/bin/sh\" ]\ncommandArgs: [ \"-c\", \"while true; do echo tick; sleep 1; done\" ]")
        .build()
        .expect("Failed to build workload");
    let workload_instance_name = ank
        .apply_workload(workload)
        .await
        .expect("Failed to apply workload")
        .added_workloads[0]
        .clone();

    let mut events_campaign = ank
        .register_event(vec!["desiredState.workloads.ticker".to_owned()])
        .await
        .expect("Failed to register events");

    // Retry until the workload is running and its logs are available.
    let mut log_campaign = None;
    for _ in 0..30 {
        let logs_request = LogsRequest {
            workload_names: vec![workload_instance_name.clone()],
            follow: true,
            ..Default::default()
        };
        if let Ok(campaign) = ank.request_logs(logs_request).await
            && !campaign.accepted_workload_names.is_empty()
        {
            log_campaign = Some(campaign);
            break;
        }
        sleep(Duration::from_secs(1)).await;
    }
    let mut log_campaign = log_campaign.expect("Logs were not accepted");

    let first = timeout(Duration::from_secs(10), log_campaign.logs_receiver.recv())
        .await
        .expect("No log received before the interruption");
    assert!(
        matches!(first, Some(LogResponse::LogEntries(_))),
        "Expected log entries, got {first:?}"
    );
    println!("[ok] logs flow before the interruption");

    // A healthy but quiet campaign must stay open: nothing is expected to close it yet.
    proxy.interrupt();
    println!("[..] connection interrupted");

    // Buffered records are still delivered, then the receiver must be closed.
    let closed = timeout(Duration::from_secs(5), async {
        while log_campaign.logs_receiver.recv().await.is_some() {}
    })
    .await;
    assert!(
        closed.is_ok(),
        "The log receiver was not closed after the connection loss"
    );
    println!("[ok] the log receiver was closed");

    let closed = timeout(Duration::from_secs(5), async {
        while events_campaign.events_receiver.recv().await.is_some() {}
    })
    .await;
    assert!(
        closed.is_ok(),
        "The events receiver was not closed after the connection loss"
    );
    println!("[ok] the events receiver was closed");

    // The SDK reconnects on its own, new requests have to work.
    let mut state = None;
    for _ in 0..20 {
        if let Ok(complete_state) = ank.get_state(vec!["workloadStates".to_owned()]).await {
            state = Some(complete_state);
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }
    assert!(state.is_some(), "get_state did not succeed after reconnect");
    println!("[ok] requests work after the reconnect");

    // A request whose answer is lost with the connection must fail right away and tell that its
    // outcome is unknown, instead of waiting for the timeout.
    proxy.set_hold_answers(true);
    let started = Instant::now();
    let (result, ()) = tokio::join!(ank.get_state(vec!["workloadStates".to_owned()]), async {
        sleep(Duration::from_millis(500)).await;
        proxy.interrupt();
    });
    proxy.set_hold_answers(false);
    assert!(
        matches!(result, Err(AnkaiosError::RequestOutcomeUnknown(_))),
        "Expected RequestOutcomeUnknown, got {result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "The request waited for its timeout"
    );
    println!("[ok] the unanswered request failed with an unknown outcome");

    let mut state = None;
    for _ in 0..20 {
        if let Ok(complete_state) = ank.get_state(vec!["workloadStates".to_owned()]).await {
            state = Some(complete_state);
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }
    assert!(state.is_some(), "get_state did not succeed after reconnect");

    // New campaigns can be started on the new connection.
    let mut new_log_campaign = ank
        .request_logs(LogsRequest {
            workload_names: vec![workload_instance_name.clone()],
            follow: true,
            ..Default::default()
        })
        .await
        .expect("Failed to request logs after the reconnect");
    let entry = timeout(
        Duration::from_secs(10),
        new_log_campaign.logs_receiver.recv(),
    )
    .await
    .expect("No log received after the reconnect");
    assert!(
        matches!(entry, Some(LogResponse::LogEntries(_))),
        "Expected log entries, got {entry:?}"
    );
    println!("[ok] a new log campaign works after the reconnect");

    ank.stop_receiving_logs(new_log_campaign)
        .await
        .expect("Failed to stop receiving logs");
    ank.delete_workload(workload_instance_name.workload_name)
        .await
        .expect("Failed to delete workload");
}
