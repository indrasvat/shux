use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shux_core::config::{Config, ConfigHandle, SnapshotConfig, SnapshotFontLoading};
use shux_raster::{FontSource, Rasterizer};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::snapshot::snapshot_fonts;

type Build = Result<Arc<Rasterizer>, String>;

pub(crate) struct SnapshotCache {
    state: Mutex<State>,
    activity: Arc<Notify>,
}

struct State {
    config: SnapshotConfig,
    fonts: Arc<Vec<FontSource>>,
    entry: Option<Entry>,
    pending_error: Option<String>,
}

struct Entry {
    build: watch::Receiver<Option<Build>>,
    marker: Arc<()>,
    idle_since: Option<Instant>,
}

struct InUse {
    marker: Option<Arc<()>>,
    activity: Arc<Notify>,
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.marker.take();
        self.activity.notify_one();
    }
}

/// Held by the blocking render, including when its RPC waiter has gone away.
pub(crate) struct SnapshotRenderer {
    rasterizer: Arc<Rasterizer>,
    _in_use: InUse,
}

impl Deref for SnapshotRenderer {
    type Target = Rasterizer;

    fn deref(&self) -> &Rasterizer {
        &self.rasterizer
    }
}

impl SnapshotRenderer {
    pub(crate) fn check_fonts(&self) -> Result<(), String> {
        self.take_font_error().map_or(Ok(()), |error| {
            tracing::warn!(%error, "snapshot renderer failed");
            Err(error.to_string())
        })
    }
}

impl SnapshotCache {
    pub(crate) fn start(config: ConfigHandle, cancel: CancellationToken) -> Arc<Self> {
        let initial = config.current();
        let mut pending_error = None;
        let mut bundled = |error: String| {
            tracing::warn!(%error, "snapshot font config rejected; using bundled fonts");
            pending_error = Some(error);
            snapshot_fonts(&Config::default()).expect("bundled chain")
        };
        let mut fonts = snapshot_fonts(&initial).unwrap_or_else(|error| bundled(error.to_string()));
        let mode = initial.snapshot.fonts;
        let entry = if mode == SnapshotFontLoading::Eager {
            let build = build_renderer(&fonts, mode).or_else(|error| {
                fonts = bundled(error);
                build_renderer(&fonts, mode)
            });
            let (_, build) = watch::channel(Some(build));
            Some(Entry {
                build,
                marker: Arc::new(()),
                idle_since: None,
            })
        } else {
            None
        };
        let cache = Arc::new(Self {
            state: Mutex::new(State {
                config: initial.snapshot,
                fonts: Arc::new(fonts),
                entry,
                pending_error,
            }),
            activity: Arc::new(Notify::new()),
        });
        let background = cache.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {},
                () = background.watch_config(config, initial) => {},
                () = background.release_idle() => {},
            }
        });
        cache
    }

    pub(crate) async fn acquire(&self) -> Result<SnapshotRenderer, shux_rpc::RpcError> {
        let (mut build, in_use) = {
            let mut state = self.state.lock().expect("snapshot cache lock");
            if let Some(error) = state.pending_error.take() {
                return Err(shux_rpc::RpcError::internal(&error));
            }
            let fonts = state.fonts.clone();
            let mode = state.config.fonts;
            let entry = state
                .entry
                .get_or_insert_with(|| self.spawn_build(fonts, mode));
            entry.idle_since = None;
            self.activity.notify_one();
            (entry.build.clone(), self.mark_in_use(&entry.marker))
        };
        let ready = build.wait_for(Option::is_some).await.map_err(|_| {
            shux_rpc::RpcError::internal("snapshot renderer build ended unexpectedly")
        })?;
        let rasterizer = ready
            .as_ref()
            .expect("ready predicate checked")
            .as_ref()
            .map_err(|error| shux_rpc::RpcError::internal(error))?
            .clone();
        Ok(SnapshotRenderer {
            rasterizer,
            _in_use: in_use,
        })
    }

    fn spawn_build(&self, fonts: Arc<Vec<FontSource>>, mode: SnapshotFontLoading) -> Entry {
        let (send, build) = watch::channel(None);
        let marker = Arc::new(());
        let in_use = self.mark_in_use(&marker);
        tokio::task::spawn_blocking(move || {
            send.send_replace(Some(build_renderer(&fonts, mode)));
            drop(in_use);
        });
        Entry {
            build,
            marker,
            idle_since: None,
        }
    }

    fn mark_in_use(&self, marker: &Arc<()>) -> InUse {
        InUse {
            marker: Some(marker.clone()),
            activity: self.activity.clone(),
        }
    }

    async fn watch_config(&self, config: ConfigHandle, mut last: Arc<Config>) {
        let changed = config.change_notify();
        loop {
            let mut notified = std::pin::pin!(changed.notified());
            notified.as_mut().enable();
            let current = config.current();
            if !Arc::ptr_eq(&current, &last) {
                last = current.clone();
                self.reload_config(current).await;
            }
            notified.await;
        }
    }

    async fn reload_config(&self, config: Arc<Config>) {
        let next = config.snapshot;
        let fonts = tokio::task::spawn_blocking(move || snapshot_fonts(&config)).await;
        let fonts = match fonts {
            Ok(Ok(fonts)) => fonts,
            Ok(Err(error)) => return self.reject_config(error.to_string()),
            Err(error) => return self.reject_config(error.to_string()),
        };
        {
            let mut state = self.state.lock().expect("snapshot cache lock");
            if *state.fonts == fonts && state.config.fonts == next.fonts {
                state.config = next;
                state.pending_error = None;
                self.activity.notify_one();
                return;
            }
        }

        let fonts = Arc::new(fonts);
        let entry = if next.fonts == SnapshotFontLoading::Eager {
            let entry = self.spawn_build(fonts.clone(), next.fonts);
            let mut build = entry.build.clone();
            match build.wait_for(Option::is_some).await {
                Ok(ready) => {
                    if let Some(Err(error)) = &*ready {
                        return self.reject_config(error.clone());
                    }
                }
                Err(error) => return self.reject_config(error.to_string()),
            }
            Some(entry)
        } else {
            None
        };
        let previous = {
            let mut state = self.state.lock().expect("snapshot cache lock");
            std::mem::replace(
                &mut *state,
                State {
                    config: next,
                    fonts,
                    entry,
                    pending_error: None,
                },
            )
            .entry
        };
        self.activity.notify_one();
        tracing::info!("snapshot font config active");
        if let Some(previous) = previous {
            tokio::task::spawn_blocking(move || drop(previous));
        }
    }

    fn reject_config(&self, error: String) {
        self.state
            .lock()
            .expect("snapshot cache lock")
            .pending_error = Some(error.clone());
        tracing::warn!(%error, "snapshot font config rejected; keeping last good fonts");
    }

    async fn release_idle(&self) {
        loop {
            let (deadline, released) = {
                let mut state = self.state.lock().expect("snapshot cache lock");
                let config = state.config;
                let deadline = state.entry.as_mut().and_then(|entry| {
                    if config.fonts == SnapshotFontLoading::Eager
                        || Arc::strong_count(&entry.marker) != 1
                    {
                        return None;
                    }
                    Some(
                        *entry.idle_since.get_or_insert_with(Instant::now)
                            + Duration::from_secs(config.idle_seconds.get().into()),
                    )
                });
                let released = if deadline.is_some_and(|at| at <= Instant::now()) {
                    state.entry.take()
                } else {
                    None
                };
                (deadline, released)
            };
            if let Some(entry) = released {
                tokio::task::spawn_blocking(move || {
                    drop(entry);
                    trim_allocator();
                    tracing::info!("snapshot renderer released");
                })
                .await
                .ok();
            } else if let Some(deadline) = deadline {
                let _ = tokio::time::timeout_at(deadline, self.activity.notified()).await;
            } else {
                self.activity.notified().await;
            }
        }
    }
}

fn build_renderer(fonts: &[FontSource], mode: SnapshotFontLoading) -> Build {
    let result = match mode {
        SnapshotFontLoading::Eager => Rasterizer::with_eager_fonts(fonts),
        SnapshotFontLoading::Lazy => Rasterizer::with_lazy_fonts(fonts),
    };
    match &result {
        Ok(_) => tracing::info!("snapshot renderer built"),
        Err(error) => tracing::warn!(%error, "snapshot renderer failed"),
    }
    result.map(Arc::new).map_err(|error| error.to_string())
}

fn trim_allocator() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: usize) -> usize;
        }
        // SAFETY: null and zero request maximal relief from all malloc zones.
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim is thread-safe, and zero requests no retained padding.
        unsafe { libc::malloc_trim(0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reload_replaces_a_renderer_whose_build_is_still_pending() {
        let config = tempfile::NamedTempFile::new().unwrap();
        let cancel = CancellationToken::new();
        let cache =
            SnapshotCache::start(ConfigHandle::load_or_default(config.path()), cancel.clone());
        let (publish, pending) = watch::channel(None);
        let original = {
            let mut state = cache.state.lock().unwrap();
            let original = build_renderer(&state.fonts, state.config.fonts).unwrap();
            state.entry = Some(Entry {
                build: pending,
                marker: Arc::new(()),
                idle_since: None,
            });
            original
        };
        let mut first = std::pin::pin!(cache.acquire());
        assert!(futures::poll!(first.as_mut()).is_pending());

        let mut next = Config::default();
        next.appearance.font = Some(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../shux-raster/assets/NotoSansMath-Regular.ttf"),
        );
        cache.reload_config(Arc::new(next)).await;
        publish.send_replace(Some(Ok(original.clone())));

        assert!(Arc::ptr_eq(&first.await.unwrap().rasterizer, &original));
        let current = cache.acquire().await.unwrap();
        assert!(!Arc::ptr_eq(&current.rasterizer, &original));
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn eager_fonts_are_ready_at_start_and_survive_the_idle_deadline() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            "[snapshot]\nfonts = \"eager\"\nidle_seconds = 1\n",
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let cache =
            SnapshotCache::start(ConfigHandle::load_or_default(file.path()), cancel.clone());
        let original = {
            let state = cache.state.lock().unwrap();
            let entry = state.entry.as_ref().expect("eager fonts built at startup");
            entry
                .build
                .borrow()
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .clone()
        };
        drop(cache.acquire().await.unwrap());
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        let next = cache.acquire().await.unwrap();
        assert!(Arc::ptr_eq(&original, &next.rasterizer));
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn an_image_request_holds_its_renderer_across_the_idle_deadline() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "[snapshot]\nidle_seconds = 1\n").unwrap();
        let cancel = CancellationToken::new();
        let cache =
            SnapshotCache::start(ConfigHandle::load_or_default(file.path()), cancel.clone());
        let first = cache.acquire().await.unwrap();
        let original = Arc::downgrade(&first.rasterizer);

        tokio::time::advance(Duration::from_secs(2)).await;
        let during_render = cache.acquire().await.unwrap();
        assert!(Arc::ptr_eq(&first.rasterizer, &during_render.rasterizer));
        drop(first);

        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(cache.state.lock().unwrap().entry.is_some());
        drop(during_render);
        shux_testkit::wait_until_async("idle renderer expiration", || async {
            cache.state.lock().unwrap().entry.is_none()
        })
        .await;

        let after_release = cache.acquire().await.unwrap();
        assert_ne!(original.as_ptr(), Arc::as_ptr(&after_release.rasterizer));
        cancel.cancel();
    }
}
