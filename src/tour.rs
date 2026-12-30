//! Getting started: a short guided tour, shown below the record on a first run and from
//! Help > Getting started. Each step says what to try and moves on by itself once you've
//! done it; Enter skips ahead, Backspace goes back, Esc closes it.

use std::sync::atomic::Ordering::Relaxed;

use winit::keyboard::KeyCode;

use crate::cmd::Cmd;
use crate::ui::*;
use crate::{library, text, App, LABEL_TEXT};

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Welcome,
    Load,
    Section,
    Scratch,
    Fader,
    Motor,
    Backing,
    BackingInTakes,
    Record,
    Done,
}

const STEPS: &[Step] = &[
    Step::Welcome,
    Step::Load,
    Step::Section,
    Step::Scratch,
    Step::Fader,
    Step::Motor,
    Step::Backing,
    Step::BackingInTakes,
    Step::Record,
    Step::Done,
];

/// How much scratching counts as having tried it: seconds of the sample moved by hand.
const SCRATCH_SECS: f64 = 3.0;
/// Fader changes that count as having tried it (cut and back, twice).
const FADER_FLIPS: u32 = 4;

/// Where things stood when the current step began, to see what you've done since.
struct Start {
    sample: (String, usize),
    region: (usize, usize),
    moved: f64,
    flips: u32,
}

pub struct Tour {
    at: usize,
    start: Start,
    /// Commands run during this step.
    seen: Vec<Cmd>,
    /// A take was being recorded during this step.
    recorded: bool,
}

impl Tour {
    fn step(&self) -> Step {
        STEPS[self.at]
    }
}

impl App {
    fn tour_start_point(&self) -> Start {
        Start { sample: (self.src.name.clone(), self.src.len()), region: self.region, moved: self.tour_moved, flips: self.fader_flips }
    }

    /// Starts the tour from the first step.
    pub fn open_tour(&mut self) {
        self.tour = Some(Tour { at: 0, start: self.tour_start_point(), seen: Vec::new(), recorded: false });
        self.dirty = true;
    }

    fn tour_go(&mut self, at: usize) {
        let start = self.tour_start_point();
        if let Some(t) = self.tour.as_mut() {
            t.at = at.min(STEPS.len() - 1);
            t.start = start;
            t.seen.clear();
            t.recorded = false;
        }
        self.dirty = true;
    }

    fn tour_next(&mut self) {
        match &self.tour {
            Some(t) if t.at + 1 < STEPS.len() => self.tour_go(t.at + 1),
            Some(_) => self.close_tour(true),
            None => {}
        }
    }

    /// Ends the tour. Finishing it (rather than closing it early) shows the key guide.
    fn close_tour(&mut self, finished: bool) {
        self.tour = None;
        if finished {
            self.show_guide = true;
        }
        self.dirty = true;
    }

    /// A command was run (from a key, a menu or a device).
    pub fn tour_saw(&mut self, cmd: Cmd) {
        if let Some(t) = self.tour.as_mut() {
            if !t.seen.contains(&cmd) {
                t.seen.push(cmd);
            }
        }
    }

    /// Enter, Backspace and Esc steer the tour while it's open. Returns whether the key
    /// was used.
    pub fn tour_key(&mut self, code: KeyCode, pressed: bool) -> bool {
        let Some(t) = &self.tour else { return false };
        let at = t.at;
        match code {
            KeyCode::Enter | KeyCode::NumpadEnter => {
                if pressed {
                    self.tour_next();
                }
                true
            }
            KeyCode::Backspace => {
                if pressed && at > 0 {
                    self.tour_go(at - 1);
                }
                true
            }
            // Esc stops fixing the beat first, if that's on.
            KeyCode::Escape if !self.fixing_beat => {
                if pressed {
                    self.close_tour(false);
                    self.say("tour closed - Help > Getting started runs it again");
                }
                true
            }
            _ => false,
        }
    }

    /// Moves on once the current step's task is done. Called every loop.
    pub fn tour_tick(&mut self) {
        let recording = self.shared.recording.load(Relaxed);
        let Some(t) = self.tour.as_mut() else { return };
        if recording {
            t.recorded = true;
        }
        let s = &t.start;
        let done = match t.step() {
            Step::Welcome | Step::BackingInTakes | Step::Done => false,
            Step::Load => !self.src.name.is_empty() && (self.src.name.clone(), self.src.len()) != s.sample,
            Step::Section => self.region != s.region,
            Step::Scratch => self.tour_moved - s.moved >= SCRATCH_SECS,
            Step::Fader => self.fader_flips - s.flips >= FADER_FLIPS,
            Step::Motor => t.seen.contains(&Cmd::Motor) && t.seen.contains(&Cmd::BackToCue),
            Step::Backing => self.backing.is_some() && self.backing_on,
            Step::Record => t.recorded && !recording,
        };
        if done {
            let next = t.at + 1;
            self.tour_go(next);
            self.say("\u{f00c} nice - next step below");
        }
    }

    /// What the current step says: its heading and paragraphs (with their colours).
    fn tour_text(&self, step: Step) -> (&'static str, Vec<(String, u32)>) {
        let takes = library::pretty(&self.takes_dir.lock().unwrap());
        let take_has = if self.backing_in_take { "your scratching and the backing track together" } else { "your scratching only, without the backing track" };
        let p = |s: &str| (s.to_string(), TEXT);
        match step {
            Step::Welcome => (
                "Welcome to CUT",
                vec![
                    p("CUT puts a sound on a record that you scratch with your hands: a mouse, a touchpad, a drawing tablet or a DJ controller."),
                    p("This tour shows the basics, one thing at a time. Each step moves on by itself once you've done it. Press Enter to begin."),
                ],
            ),
            Step::Load => (
                "Put a sound on the record",
                vec![
                    p(if self.wayland { "Press O to open a sound file (WAV, MP3, FLAC and more)." } else { "Press O to open a sound file (WAV, MP3, FLAC and more), or drag one onto this window." }),
                    p("No file handy? Press W, play something on your computer (a YouTube video, a song), then press W again. CUT records it and puts it on the record."),
                ],
            ),
            Step::Section => (
                "Pick the part to scratch",
                vec![p("The long waveform at the top is your whole sound. Drag across it to pick just the part you want on the record, like one word or one hit. Press A to select all of the loaded file.")],
            ),
            Step::Scratch => ("Scratch", scratch_text().into_iter().map(|s| (s, TEXT)).collect()),
            Step::Fader => (
                "Cut the sound with the fader",
                vec![p("The fader switches the sound off and on, and scratches get their rhythm from it. Hold Space to cut the sound, and let go to bring it back. Try it while you scratch.")],
            ),
            Step::Motor => (
                "Let it play, then go back",
                vec![p("M starts the record turning on its own, and M again stops it. C jumps back to the cue: the start of your part, where each scratch begins. Try both.")],
            ),
            Step::Backing => (
                "Add a beat: the backing track",
                vec![
                    p("A backing track is a beat or song that plays underneath while you scratch, so you can play along to it. You don't scratch it; it just plays."),
                    p("Y loads one (any music file), and B plays or pauses it. Its volume is separate from the record's: Backing > Volume up / down. No beat to hand? Press Enter to skip this."),
                ],
            ),
            Step::BackingInTakes => (
                "Is the beat in your recordings?",
                vec![
                    p("You always hear the backing track. Your choice is whether your recordings (takes) include it:"),
                    p("Left out, the normal setting: a take is your scratching alone, ready to put over the beat in a music program."),
                    p("Recorded too: turn on Backing > Record it into takes, to share a clip as it sounded. Turn it off again to leave the beat out."),
                    (format!("Right now takes record {take_has}. The bottom bar shows IN TAKES in red when the beat is recorded."), GREEN),
                ],
            ),
            Step::Record => (
                "Record a take",
                vec![
                    (format!("R starts recording, and R again stops. Each take is saved as its own file in {takes}."), TEXT),
                    (format!("Right now takes record {take_has}."), GREEN),
                    p("When a take starts, the backing track jumps back to its beginning, so every take lines up with the beat."),
                ],
            ),
            Step::Done => (
                "That's the basics",
                vec![
                    p("H shows every key. Alt (or F10) opens the menus, where everything else is: saving your part (S), hot cues (F2 to F4), how sensitive scratching is, a click to play in time, and more."),
                    p("Help > Getting started runs this tour again. Press Enter to finish."),
                ],
            ),
        }
    }

    /// The panel's width for an area `aw` wide.
    fn tour_width(aw: i32) -> i32 {
        aw.min(900)
    }

    /// How tall the current step's panel needs to be in an area `aw` wide, so the record
    /// can shrink to make room.
    pub fn tour_height(&self, f: &mut text::Fonts, aw: i32) -> i32 {
        let Some(t) = &self.tour else { return 0 };
        let (_, body) = self.tour_text(t.step());
        let inner = Self::tour_width(aw) - 2 * PAD;
        let lines: i32 = body.iter().map(|(s, _)| wrap(f, s, inner, BODY_PX).len() as i32).sum();
        HEAD_H + lines * LINE_H + (body.len() as i32 - 1).max(0) * PARA_GAP + FOOT_H
    }

    /// Draws the current step into `area` (below the record, where the key guide goes).
    pub fn draw_tour(&self, c: &mut Canvas, f: &mut text::Fonts, area: (i32, i32, i32, i32)) {
        let Some(t) = &self.tour else { return };
        let (ax, ay, aw, ah) = area;
        if ah < HEAD_H + FOOT_H {
            return;
        }
        let pw = Self::tour_width(aw);
        let x0 = ax + (aw - pw) / 2;
        c.boxed(x0, ay, pw, ah, 0x14141b, PURPLE);
        c.rect(x0, ay, pw, 3, PURPLE);
        let inner = pw - 2 * PAD;
        let (head, body) = self.tour_text(t.step());
        f.draw(c, x0 + PAD, ay + 13, head, WHITE, 19.0, true);
        let count = format!("GETTING STARTED  {} / {}", t.at + 1, STEPS.len());
        let cw = f.width(&count, 13.0, true);
        f.draw(c, x0 + pw - PAD - cw, ay + 17, &count, LILAC, 13.0, true);
        let mut y = ay + HEAD_H;
        // Leave room for the key hints along the bottom.
        let bottom = ay + ah - FOOT_H;
        'paras: for (para, col) in &body {
            for line in wrap(f, para, inner, BODY_PX) {
                if y + LINE_H > bottom + 4 {
                    break 'paras;
                }
                f.draw(c, x0 + PAD, y, &line, *col, BODY_PX, false);
                y += LINE_H;
            }
            y += PARA_GAP;
        }
        let last = t.at + 1 == STEPS.len();
        let mut hints = vec![("Enter", if last { "finish" } else { "next" })];
        if t.at > 0 {
            hints.push(("Backspace", "back"));
        }
        hints.push(("Esc", "close"));
        let mut hx = x0 + PAD;
        let hy = ay + ah - 30;
        for (k, d) in hints {
            let kw = f.width(k, 13.0, true) + 12;
            c.boxed(hx, hy, kw, 22, 0x0d2410, 0x1d5a22);
            f.draw(c, hx + 6, hy + 3, k, GREEN, 13.0, true);
            hx += kw + 6;
            hx += f.draw(c, hx, hy + 3, d, LABEL_TEXT, 13.0, false) + 16;
        }
    }
}

/// Panel measurements: side padding, heading band, body text, and the key hints band.
const PAD: i32 = 20;
const HEAD_H: i32 = 46;
const BODY_PX: f32 = 15.0;
const LINE_H: i32 = 21;
const PARA_GAP: i32 = 7;
const FOOT_H: i32 = 38;

/// How to scratch with what this system can read.
fn scratch_text() -> Vec<String> {
    let mut v = vec!["Grab the record and move it back and forth. Mouse: click the record and drag. Drawing tablet: one finger on its touch surface.".to_string()];
    #[cfg(target_os = "linux")]
    v.push("Touchpad: put two fingers down to grab the record, slide them to scratch, and lift them to let go.".into());
    #[cfg(not(target_os = "linux"))]
    v.push("Touchpad: slide two fingers on it, as if scrolling. CUT holds the record while your fingers move. Or press the pad down and drag.".into());
    v.push("Holding Shift holds the record still, like resting your hand on it.".into());
    v
}

/// Splits `s` into lines no wider than `width` pixels.
fn wrap(f: &mut text::Fonts, s: &str, width: i32, px: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let next = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
        if !cur.is_empty() && f.width(&next, px, false) > width {
            lines.push(std::mem::take(&mut cur));
            cur = word.to_string();
        } else {
            cur = next;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}
