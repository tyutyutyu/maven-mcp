//! Runs one job per item on a bounded number of threads and returns the results in item
//! order, so what they are merged into does not depend on scheduling.

use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use super::archive_scan::{CENTRAL_HEADER_BYTES, MAX_CENTRAL_DIRECTORY_BYTES, TAIL_BYTES};

/// Allowance for what the ZIP reader and the name listing hold for one entry of a JAR while
/// it is read.
const ENTRY_METADATA_BYTES: u64 = 512;

/// Upper bounds of the buffers that the second and each further worker of a build with
/// `workers` workers hold while they read: for one of the next largest artifacts each, its
/// loaded central directory, the metadata of its entries and one inflated class file of up
/// to `max_entry_bytes`. The largest artifact is the one a single worker holds as well.
pub(crate) fn extra_worker_bytes(
    artifact_bytes: impl IntoIterator<Item = u64>,
    workers: usize,
    max_entry_bytes: usize,
) -> Vec<u64> {
    let jar_entries = crate::config::max_jar_entries() as u64;
    let mut buffers = artifact_bytes
        .into_iter()
        .map(|length| {
            let directory = length.min(MAX_CENTRAL_DIRECTORY_BYTES + TAIL_BYTES);
            let entries = (directory / CENTRAL_HEADER_BYTES).min(jar_entries);
            (directory + entries.saturating_mul(ENTRY_METADATA_BYTES))
                .saturating_add(max_entry_bytes as u64)
        })
        .collect::<Vec<_>>();
    buffers.sort_unstable_by(|left, right| right.cmp(left));
    buffers.into_iter().take(workers).skip(1).collect()
}

/// Runs `job` for every item on at most `workers` threads, the calling one included. After a
/// failure no later item is started, but every earlier one still runs, so the reported error
/// is the one of the first item that fails on its own. After `cancel` is cancelled no item is
/// started and the call fails; a running job has to observe `cancel` itself.
pub(super) fn map_in_order<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    cancel: &CancellationToken,
    job: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let next = AtomicUsize::new(0);
    let first_failed = AtomicUsize::new(usize::MAX);
    let run = || {
        let mut done = Vec::new();
        while !cancel.is_cancelled() {
            let position = next.fetch_add(1, Ordering::Relaxed);
            if position >= items.len() || position > first_failed.load(Ordering::Relaxed) {
                break;
            }
            let result = job(&items[position]);
            if result.is_err() {
                first_failed.fetch_min(position, Ordering::Relaxed);
            }
            done.push((position, result));
        }
        done
    };
    // Events of the workers belong to the subscriber and the tool call span of the caller.
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let span = tracing::Span::current();
    let mut done = std::thread::scope(|scope| {
        // Should the system refuse a thread, the ones that exist do the work.
        let threads = (1..workers.min(items.len()))
            .map_while(|_| {
                std::thread::Builder::new()
                    .name("index-worker".to_owned())
                    .spawn_scoped(scope, || {
                        tracing::dispatcher::with_default(&dispatch, || span.in_scope(run))
                    })
                    .ok()
            })
            .collect::<Vec<_>>();
        let mut done = run();
        for thread in threads {
            match thread.join() {
                Ok(results) => done.extend(results),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        done
    });
    crate::blocking::checkpoint_token(cancel)?;
    done.sort_unstable_by_key(|(position, _)| *position);
    done.into_iter().map(|(_, result)| result).collect()
}
