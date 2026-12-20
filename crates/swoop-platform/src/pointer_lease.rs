//! Non-intrusive pointer lease: borrows the OS cursor only for the duration of a click,
//! accumulates physical user mouse deltas during the loan, and restores the cursor cleanly.

use std::sync::Mutex;
use std::time::{Duration, Instant};
use swoop_vision::PhysicalPoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    Free,
    Borrowed {
        since: Instant,
        max_duration: Duration,
        home: PhysicalPoint,
        last_physical: PhysicalPoint,
        delta_x: i32,
        delta_y: i32,
    },
    /// Left over a hover target so a hover menu stays open; user's next movement returns home.
    Parked {
        home: PhysicalPoint,
    },
}

#[derive(Debug)]
struct Inner {
    hold: Hold,
    last_move: Option<Instant>,
    last_click: Option<Instant>,
    last_key: Option<Instant>,
}

/// Decision returned to the low-level mouse hook when a physical mouse move occurs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MoveVerdict {
    /// Suppress forwarding the raw move while a click loan is active (delta is preserved).
    pub suppress: bool,
    /// If `Some(pt)`, warp the pointer to `pt` immediately (used when leaving `Parked` state).
    pub warp_to: Option<PhysicalPoint>,
}

/// Thread-safe pointer lease shared between the input hook and action executor.
pub struct PointerLease {
    inner: Mutex<Inner>,
}

impl Default for PointerLease {
    fn default() -> Self {
        Self::new()
    }
}

impl PointerLease {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                hold: Hold::Free,
                last_move: None,
                last_click: None,
                last_key: None,
            }),
        }
    }

    /// Record a real (non-injected) physical mouse movement event.
    pub fn on_physical_move(&self, pos: PhysicalPoint) -> MoveVerdict {
        let Ok(mut s) = self.inner.lock() else {
            return MoveVerdict::default();
        };
        s.last_move = Some(Instant::now());

        match s.hold {
            Hold::Free => MoveVerdict::default(),
            Hold::Borrowed {
                since,
                max_duration,
                home,
                last_physical,
                delta_x,
                delta_y,
            } => {
                if since.elapsed() > max_duration {
                    s.hold = Hold::Free;
                    return MoveVerdict::default();
                }
                s.hold = Hold::Borrowed {
                    since,
                    max_duration,
                    home,
                    last_physical: pos,
                    delta_x: delta_x.saturating_add(pos.x - last_physical.x),
                    delta_y: delta_y.saturating_add(pos.y - last_physical.y),
                };
                MoveVerdict {
                    suppress: true,
                    warp_to: None,
                }
            }
            Hold::Parked { home } => {
                s.hold = Hold::Free;
                MoveVerdict {
                    suppress: false,
                    warp_to: Some(home),
                }
            }
        }
    }

    /// Record a real (non-injected) physical mouse button click.
    pub fn on_physical_click(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.last_click = Some(Instant::now());
            if matches!(s.hold, Hold::Parked { .. }) {
                s.hold = Hold::Free;
            }
        }
    }

    /// Record a real (non-injected) physical keyboard key press.
    pub fn on_physical_key(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.last_key = Some(Instant::now());
        }
    }

    /// True if the user has not moved the mouse, clicked, or typed within `idle_gap`.
    pub fn is_user_idle(&self, idle_gap: Duration) -> bool {
        let Ok(s) = self.inner.lock() else {
            return true;
        };
        let recently = |t: Option<Instant>| t.is_some_and(|ts| ts.elapsed() < idle_gap);
        !recently(s.last_move) && !recently(s.last_click) && !recently(s.last_key)
    }

    /// Begin borrowing the cursor from `home` for up to `max_duration`.
    pub fn begin_loan(&self, home: PhysicalPoint, max_duration: Duration) {
        if let Ok(mut s) = self.inner.lock() {
            let saved_home = match s.hold {
                Hold::Parked { home: prev } => prev,
                _ => home,
            };
            s.hold = Hold::Borrowed {
                since: Instant::now(),
                max_duration,
                home: saved_home,
                last_physical: saved_home,
                delta_x: 0,
                delta_y: 0,
            };
        }
    }

    /// Finish the current loan. Returns `Some(restore_point)` when the cursor should return home
    /// (with any accumulated user mouse movement added back), or `None` when parked for hover.
    pub fn end_loan(&self, park_for_hover: bool) -> Option<PhysicalPoint> {
        let Ok(mut s) = self.inner.lock() else {
            return None;
        };
        match s.hold {
            Hold::Borrowed {
                home,
                delta_x,
                delta_y,
                ..
            } => {
                if park_for_hover {
                    s.hold = Hold::Parked { home };
                    None
                } else {
                    s.hold = Hold::Free;
                    Some(PhysicalPoint {
                        x: home.x.saturating_add(delta_x),
                        y: home.y.saturating_add(delta_y),
                    })
                }
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_user_movement_delta_across_click_loan() {
        let lease = PointerLease::new();
        let home = PhysicalPoint { x: 500, y: 300 };
        lease.begin_loan(home, Duration::from_secs(1));

        // User nudges mouse (+18, -12) while executor is mid-click.
        let verdict = lease.on_physical_move(PhysicalPoint { x: 518, y: 288 });
        assert!(verdict.suppress);

        let restore = lease.end_loan(false).expect("should return restore point");
        assert_eq!(restore, PhysicalPoint { x: 518, y: 288 });
    }

    #[test]
    fn parked_hover_warps_home_on_next_user_move() {
        let lease = PointerLease::new();
        let home = PhysicalPoint { x: 100, y: 200 };
        lease.begin_loan(home, Duration::from_secs(1));
        assert!(lease.end_loan(true).is_none());

        let verdict = lease.on_physical_move(PhysicalPoint { x: 900, y: 500 });
        assert_eq!(verdict.warp_to, Some(home));
    }
}
