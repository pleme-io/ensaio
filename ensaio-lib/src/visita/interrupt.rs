use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

pub const SIGINT: i32 = 2;
pub const SIGTERM: i32 = 15;

#[derive(Debug, Clone, Default)]
pub struct Interrupt(Arc<AtomicI32>);

impl Interrupt {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trip(&self, signal: i32) {
        let _ = self
            .0
            .compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
    }

    #[must_use]
    pub fn signal(&self) -> Option<i32> {
        match self.0.load(Ordering::SeqCst) {
            0 => None,
            s => Some(s),
        }
    }

    #[must_use]
    pub fn reason(&self) -> Option<String> {
        self.signal().map(|s| {
            format!(
                "interrupted by {}; undoing every placed fixture from the persisted plan before exit",
                name(s)
            )
        })
    }

    pub fn install() -> Result<Self, String> {
        let me = Self::new();
        let flag = me.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("visita-interrupt".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                rt.block_on(async move {
                    use tokio::signal::unix::{SignalKind, signal};
                    let streams = (
                        signal(SignalKind::interrupt()),
                        signal(SignalKind::terminate()),
                    );
                    let (mut int, mut term) = match streams {
                        (Ok(i), Ok(t)) => (i, t),
                        (Err(e), _) | (_, Err(e)) => {
                            let _ = ready_tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(()));
                    loop {
                        tokio::select! {
                            _ = int.recv() => flag.trip(SIGINT),
                            _ = term.recv() => flag.trip(SIGTERM),
                        }
                    }
                });
            })
            .map_err(|e| format!("interrupt handler thread: {e}"))?;
        ready_rx
            .recv()
            .map_err(|e| format!("interrupt handler thread: {e}"))?
            .map_err(|e| format!("interrupt handler: {e}"))?;
        Ok(me)
    }
}

#[must_use]
pub fn name(signal: i32) -> &'static str {
    match signal {
        SIGINT => "SIGINT",
        SIGTERM => "SIGTERM",
        _ => "a signal",
    }
}

#[must_use]
pub fn exit_code(signal: i32) -> i32 {
    128 + signal
}
