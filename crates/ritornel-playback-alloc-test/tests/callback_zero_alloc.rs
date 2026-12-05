//! Verifies that the real-time audio callback allocates and deallocates zero
//! bytes across steady playback, volume ramps, gapless handoffs, pause/resume,
//! seeks, underruns, and clear/silence transitions.

#![allow(unsafe_code, clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ritornel_engine::playback::{
    End, Event, FileFacts, LocalAudioBackend, Played, Renderer, TrackMeta, VolumeAsked,
};

struct CountingAlloc;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
    static DEALLOCS: Cell<usize> = const { Cell::new(0) };
    static CALLBACK_CALLS: Cell<usize> = const { Cell::new(0) };
}

fn measure_callback(run: &mut dyn FnMut()) {
    CALLBACK_CALLS.with(|n| n.set(n.get() + 1));
    ARMED.with(|a| a.set(true));
    run();
    ARMED.with(|a| a.set(false));
}

// SAFETY: delegates directly to `System` while tracking thread-local counts.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.with(|n| n.set(n.get() + 1));
        }
        // SAFETY: forwards valid layout directly to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ARMED.with(Cell::get) {
            DEALLOCS.with(|n| n.set(n.get() + 1));
        }
        // SAFETY: forwards valid pointer and layout allocated by `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.with(|n| n.set(n.get() + 1));
        }
        // SAFETY: forwards valid pointer, layout, and new size to `System`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn check_callbacks_zero_alloc<T>(label: &str, require_call: bool, f: impl FnOnce() -> T) -> T {
    ALLOCS.with(|n| n.set(0));
    DEALLOCS.with(|n| n.set(0));
    CALLBACK_CALLS.with(|n| n.set(0));
    let out = f();
    let allocs = ALLOCS.with(Cell::get);
    let deallocs = DEALLOCS.with(Cell::get);
    let calls = CALLBACK_CALLS.with(Cell::get);
    if require_call {
        assert!(calls > 0, "{label}: expected at least one callback render");
    }
    assert_eq!(
        (allocs, deallocs),
        (0, 0),
        "{label}: audio callback performed heap operations across {calls} renders \
         (allocs={allocs}, deallocs={deallocs})"
    );
    out
}

fn assert_callbacks_zero_alloc<T>(label: &str, f: impl FnOnce() -> T) -> T {
    check_callbacks_zero_alloc(label, true, f)
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/audio")
        .join(name)
}

fn facts(path: &Path) -> FileFacts {
    FileFacts::of(&std::fs::metadata(path).unwrap())
}

#[test]
fn audio_callback_does_zero_heap_allocations_across_full_lifecycle() {
    let g1 = fixture("g1.flac");
    let g2 = fixture("g2.flac");
    let meta = TrackMeta::default();

    let (mut backend, driver) = LocalAudioBackend::stepped(48_000, 2);
    let mut buf = [0.0_f32; 512];
    // Warm up the test driver's `std::sync::Mutex` (on macOS, std lazily
    // heap-allocates `os_unfair_lock` on first lock; the real cpal callback
    // owns `Callback` directly with no mutex).
    assert_eq!(driver.render_into(&mut []), 0);
    // Arm the allocator around every real `Callback::render` invocation,
    // including control-driven replacement/clear renders inside `notify_control`,
    // while leaving decoder/command-side allocations outside the measurement.
    driver.set_render_scope(Some(measure_callback));

    // Silent callback before any track is loaded.
    assert_eq!(
        assert_callbacks_zero_alloc("idle silence", || driver.render_into(&mut buf)),
        0
    );

    // Load span 1, queue gapless span 2, and start playback.
    assert_callbacks_zero_alloc("load span 1", || {
        backend.load(&g1, facts(&g1), &meta, 0, 1).unwrap();
    });
    assert!(
        check_callbacks_zero_alloc("queue_next command", false, || {
            backend.queue_next(&g2, facts(&g2), &meta, 2).unwrap()
        })
        .is_some()
    );
    assert_callbacks_zero_alloc("play command", || backend.play());

    // Step until span 1 produces real audio and begins.
    let mut rendered_any = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rendered_any {
        assert!(Instant::now() < deadline, "decoder did not fill ring");
        if assert_callbacks_zero_alloc("play start", || driver.render_into(&mut buf)) > 0 {
            rendered_any = true;
        } else {
            std::thread::yield_now();
        }
    }

    // Volume ramp + callback render.
    assert_callbacks_zero_alloc("volume command", || {
        backend.set_output_volume(0.5, false, VolumeAsked::BOTH);
    });
    for _ in 0..8 {
        assert_callbacks_zero_alloc("volume ramp", || driver.render_into(&mut buf));
    }

    // Pause ramp, silent render while paused, and resume ramp (decoder already running).
    assert_callbacks_zero_alloc("pause command", || backend.pause());
    for _ in 0..8 {
        assert_callbacks_zero_alloc("pause fade and silence", || driver.render_into(&mut buf));
    }
    assert_callbacks_zero_alloc("resume command", || backend.play());

    // Step across the gapless handoff from span 1 into span 2.
    let mut joined = false;
    let mut began_2 = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(joined && began_2) {
        assert!(Instant::now() < deadline, "gapless handoff did not occur");
        let n = assert_callbacks_zero_alloc("gapless play and handoff", || {
            driver.render_into(&mut buf)
        });
        if n == 0 {
            std::thread::yield_now();
        }
        for event in backend.drain() {
            match event {
                Event::Ended {
                    span: 1,
                    played:
                        Played::Frames {
                            count: frames,
                            rate_hz: 48_000,
                        },
                    end: End::Joined { next: 2 },
                    ..
                } if frames > 0 => joined = true,
                Event::Began { span: 2, .. } => began_2 = true,
                _ => {}
            }
        }
    }

    // Seek within span 2 -> span 3 (measures the replacement fade & Install
    // inside `Callback::render`), then drain to EOF and step through silence.
    assert_callbacks_zero_alloc("seek replacement fade and install", || {
        backend.seek(2, 100, 3).unwrap();
    });
    let mut drained = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !drained {
        assert!(Instant::now() < deadline, "span 3 did not drain");
        let n = assert_callbacks_zero_alloc("post-seek play and drain", || {
            driver.render_into(&mut buf)
        });
        if n == 0 {
            std::thread::yield_now();
        }
        for event in backend.drain() {
            if matches!(
                event,
                Event::Ended {
                    span: 3,
                    end: End::Drained,
                    ..
                }
            ) {
                drained = true;
            }
        }
    }

    // Trailing silence frames after drain and after unload (Clear).
    for _ in 0..4 {
        assert_callbacks_zero_alloc("post-drain silence", || driver.render_into(&mut buf));
    }
    assert_callbacks_zero_alloc("unload clear", || backend.unload());
    assert_eq!(
        assert_callbacks_zero_alloc("post-clear silence", || driver.render_into(&mut buf)),
        0
    );
    driver.set_render_scope(None);
}
