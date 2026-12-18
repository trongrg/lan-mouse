//! Translate a Mac peer's modifiers into Windows ones, so Mac shortcuts work
//! the same on Windows: Cmd -> Ctrl (Cmd+C copies), Cmd+Tab -> Alt+Tab,
//! Cmd+Space -> Win (Start search, like Spotlight), Ctrl+Cmd+Q -> lock.
//! Option stays Alt and Ctrl stays Ctrl.
//!
//! shortcut: assumes every peer is a Mac; make it a per-client option if a
//! Windows or Linux peer ever sends keys here.

// Linux keycodes (what Lan Mouse sends)
const KEY_TAB: u32 = 15;
const KEY_Q: u32 = 16;
const KEY_LEFT_CTRL: u32 = 29;
const KEY_LEFT_ALT: u32 = 56;
const KEY_SPACE: u32 = 57;
const KEY_RIGHT_CTRL: u32 = 97;
const KEY_LEFT_META: u32 = 125;
const KEY_RIGHT_META: u32 = 126;

#[derive(Debug, PartialEq)]
pub(crate) enum Out {
    Key(u32, u8),
    Lock,
}

#[derive(Default, PartialEq)]
enum CmdMode {
    /// Cmd is held and sent as Ctrl
    #[default]
    Ctrl,
    /// Cmd+Tab turned it into Alt until Cmd is released
    Alt,
    /// Cmd+Space already sent Win; Cmd sends nothing more
    Used,
}

#[derive(Default)]
pub(crate) struct MacKeys {
    cmd: Option<u32>,
    mode: CmdMode,
    ctrl: bool,
}

fn ctrl_for(cmd: u32) -> u32 {
    if cmd == KEY_RIGHT_META {
        KEY_RIGHT_CTRL
    } else {
        KEY_LEFT_CTRL
    }
}

impl MacKeys {
    /// state: 1 = pressed, 0 = released (as in KeyboardEvent::Key)
    pub(crate) fn map(&mut self, key: u32, state: u8) -> Vec<Out> {
        use Out::Key;
        if key == KEY_LEFT_CTRL || key == KEY_RIGHT_CTRL {
            self.ctrl = state == 1;
        }
        if key == KEY_LEFT_META || key == KEY_RIGHT_META {
            return match state {
                1 => {
                    self.cmd = Some(key);
                    self.mode = CmdMode::Ctrl;
                    vec![Key(ctrl_for(key), 1)]
                }
                0 => {
                    self.cmd = None;
                    match std::mem::take(&mut self.mode) {
                        CmdMode::Ctrl => vec![Key(ctrl_for(key), 0)],
                        CmdMode::Alt => vec![Key(KEY_LEFT_ALT, 0)],
                        CmdMode::Used => vec![],
                    }
                }
                _ => vec![],
            };
        }
        if let (Some(cmd), 1) = (self.cmd, state) {
            if self.mode == CmdMode::Ctrl && key == KEY_TAB {
                self.mode = CmdMode::Alt;
                return vec![Key(ctrl_for(cmd), 0), Key(KEY_LEFT_ALT, 1), Key(KEY_TAB, 1)];
            }
            if self.mode == CmdMode::Ctrl && key == KEY_SPACE {
                self.mode = CmdMode::Used;
                return vec![
                    Key(ctrl_for(cmd), 0),
                    Key(KEY_LEFT_META, 1),
                    Key(KEY_LEFT_META, 0),
                ];
            }
            // LockWorkStation, because SendInput cannot send Win+L
            if self.ctrl && key == KEY_Q {
                return vec![Out::Lock];
            }
        }
        vec![Key(key, state)]
    }
}

#[cfg(test)]
mod tests {
    use super::Out::{Key, Lock};
    use super::*;

    const C: u32 = 46;

    #[test]
    fn cmd_c_is_ctrl_c() {
        let mut m = MacKeys::default();
        assert_eq!(m.map(KEY_LEFT_META, 1), vec![Key(KEY_LEFT_CTRL, 1)]);
        assert_eq!(m.map(C, 1), vec![Key(C, 1)]);
        assert_eq!(m.map(C, 0), vec![Key(C, 0)]);
        assert_eq!(m.map(KEY_LEFT_META, 0), vec![Key(KEY_LEFT_CTRL, 0)]);
    }

    #[test]
    fn cmd_tab_is_alt_tab_until_cmd_released() {
        let mut m = MacKeys::default();
        m.map(KEY_LEFT_META, 1);
        assert_eq!(
            m.map(KEY_TAB, 1),
            vec![Key(KEY_LEFT_CTRL, 0), Key(KEY_LEFT_ALT, 1), Key(KEY_TAB, 1)]
        );
        assert_eq!(m.map(KEY_TAB, 0), vec![Key(KEY_TAB, 0)]);
        assert_eq!(m.map(KEY_TAB, 1), vec![Key(KEY_TAB, 1)]);
        assert_eq!(m.map(KEY_LEFT_META, 0), vec![Key(KEY_LEFT_ALT, 0)]);
        // next Cmd is Ctrl again
        assert_eq!(m.map(KEY_LEFT_META, 1), vec![Key(KEY_LEFT_CTRL, 1)]);
    }

    #[test]
    fn cmd_space_taps_win() {
        let mut m = MacKeys::default();
        m.map(KEY_RIGHT_META, 1);
        assert_eq!(
            m.map(KEY_SPACE, 1),
            vec![
                Key(KEY_RIGHT_CTRL, 0),
                Key(KEY_LEFT_META, 1),
                Key(KEY_LEFT_META, 0)
            ]
        );
        assert_eq!(m.map(KEY_RIGHT_META, 0), vec![]);
    }

    #[test]
    fn ctrl_cmd_q_locks() {
        let mut m = MacKeys::default();
        m.map(KEY_LEFT_CTRL, 1);
        m.map(KEY_LEFT_META, 1);
        assert_eq!(m.map(KEY_Q, 1), vec![Lock]);
    }

    #[test]
    fn option_and_ctrl_unchanged() {
        let mut m = MacKeys::default();
        assert_eq!(m.map(KEY_LEFT_ALT, 1), vec![Key(KEY_LEFT_ALT, 1)]);
        assert_eq!(m.map(KEY_LEFT_CTRL, 1), vec![Key(KEY_LEFT_CTRL, 1)]);
    }
}
