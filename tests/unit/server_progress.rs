use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rmcp::model::NumberOrString;
use tokio::sync::mpsc;

use super::*;

const NEVER_AGAIN: Duration = Duration::from_secs(3600);
const DEADLINE: Duration = Duration::from_secs(10);

/// A send that records each progress value and succeeds.
fn recording(
    values: mpsc::UnboundedSender<f64>,
) -> impl FnMut(f64) -> std::future::Ready<Result<(), io::Error>> {
    move |progress| {
        values.send(progress).expect("receiver is alive");
        std::future::ready(Ok(()))
    }
}

/// The first `count` progress values, waited for while the work of the call still runs.
async fn received(values: &mut mpsc::UnboundedReceiver<f64>, count: usize) -> Vec<f64> {
    let mut received = Vec::new();
    while received.len() < count {
        let value = tokio::time::timeout(DEADLINE, values.recv())
            .await
            .expect("a progress value in time");
        received.push(value.expect("sender is alive"));
    }
    received
}

#[test]
fn the_interval_is_fifteen_seconds() {
    assert_eq!(PROGRESS_HEARTBEAT_INTERVAL, Duration::from_secs(15));
}

#[test]
fn a_notification_carries_only_the_token_the_value_and_a_constant_message() {
    let token = ProgressToken(NumberOrString::Number(7));

    let notification = heartbeat_notification(token.clone(), 3.0);

    let expected = serde_json::json!({
        "progressToken": 7,
        "progress": 3.0,
        "message": "running",
    });
    assert_eq!(notification.progress_token, token);
    assert_eq!(serde_json::to_value(notification).unwrap(), expected);
}

#[tokio::test]
async fn the_first_value_is_sent_without_waiting_for_the_interval() {
    let (sender, mut values) = mpsc::unbounded_channel();

    let first = with_heartbeat(NEVER_AGAIN, recording(sender), received(&mut values, 1)).await;

    assert_eq!(first, [1.0]);
}

#[tokio::test]
async fn work_that_ends_at_once_is_still_reported_once() {
    let (sender, mut values) = mpsc::unbounded_channel();

    let output = with_heartbeat(NEVER_AGAIN, recording(sender), async { "done" }).await;

    assert_eq!(output, "done");
    assert_eq!(values.recv().await, Some(1.0));
    assert_eq!(values.recv().await, None);
}

#[tokio::test]
async fn values_increase_strictly_with_every_interval() {
    let (sender, mut values) = mpsc::unbounded_channel();

    let first = with_heartbeat(
        Duration::from_millis(1),
        recording(sender),
        received(&mut values, 4),
    )
    .await;

    assert_eq!(first, [1.0, 2.0, 3.0, 4.0]);
}

#[tokio::test]
async fn a_failed_send_stops_the_heartbeat_and_keeps_the_result() {
    let mut calls = 0;
    let send = |_| {
        calls += 1;
        std::future::ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)))
    };

    // Several intervals pass while the work runs.
    let output = with_heartbeat(Duration::from_millis(1), send, async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        "done"
    })
    .await;

    assert_eq!(output, "done");
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn a_send_in_progress_completes_before_the_result_is_returned() {
    let sent = Arc::new(AtomicBool::new(false));
    let send = |_| {
        let sent = Arc::clone(&sent);
        async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            sent.store(true, Ordering::SeqCst);
            Ok::<_, io::Error>(())
        }
    };

    with_heartbeat(NEVER_AGAIN, send, async {}).await;

    assert!(sent.load(Ordering::SeqCst));
}
