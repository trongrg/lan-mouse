//! Queue between the event loop and a thread that injects input slowly.
//! Motion that is still waiting is added up, so a backlog of small moves
//! becomes one move; everything else keeps its place in the order.

use std::sync::mpsc::Receiver;

#[derive(Debug, PartialEq)]
pub(crate) enum Item<T> {
    Motion { dx: i32, dy: i32 },
    Other(T),
}

/// Reading side of the queue.
pub(crate) struct MotionQueue<T> {
    rx: Receiver<Item<T>>,
    /// taken from the channel while looking for more motion
    next: Option<Item<T>>,
}

impl<T> MotionQueue<T> {
    pub(crate) fn new(rx: Receiver<Item<T>>) -> Self {
        Self { rx, next: None }
    }
}

impl<T> Iterator for MotionQueue<T> {
    type Item = Item<T>;

    /// Blocks until there is an item. `None` once all senders are gone and
    /// the queue is empty.
    fn next(&mut self) -> Option<Item<T>> {
        let first = match self.next.take() {
            Some(item) => item,
            None => self.rx.recv().ok()?,
        };
        let Item::Motion { mut dx, mut dy } = first else {
            return Some(first);
        };
        while let Ok(item) = self.rx.try_recv() {
            match item {
                Item::Motion { dx: x, dy: y } => {
                    dx = dx.saturating_add(x);
                    dy = dy.saturating_add(y);
                }
                other => {
                    self.next = Some(other);
                    break;
                }
            }
        }
        Some(Item::Motion { dx, dy })
    }
}

#[cfg(test)]
mod tests {
    use super::Item::{Motion, Other};
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn waiting_motion_is_merged_and_order_is_kept() {
        let (tx, rx) = channel();
        for item in [
            Motion { dx: 1, dy: 2 },
            Motion { dx: 3, dy: -5 },
            Other("down"),
            Motion { dx: 10, dy: 0 },
            Motion { dx: -4, dy: 1 },
            Other("up"),
            Other("key"),
            Motion { dx: 7, dy: 7 },
        ] {
            tx.send(item).unwrap();
        }
        drop(tx);
        assert_eq!(
            MotionQueue::new(rx).collect::<Vec<_>>(),
            vec![
                Motion { dx: 4, dy: -3 },
                Other("down"),
                Motion { dx: 6, dy: 1 },
                Other("up"),
                Other("key"),
                Motion { dx: 7, dy: 7 },
            ]
        );
    }

    #[test]
    fn single_motion_is_not_held_back() {
        let (tx, rx) = channel::<Item<()>>();
        let mut queue = MotionQueue::new(rx);
        tx.send(Motion { dx: 1, dy: 1 }).unwrap();
        // the sender is still alive: waiting for more would block here
        assert_eq!(queue.next(), Some(Motion { dx: 1, dy: 1 }));
    }
}
