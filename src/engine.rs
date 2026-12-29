//! Karar mantığı: fare ne zaman geçer, tuşlar nereye gider.
//! Windows'a dokunmaz, bu yüzden tek başına test edilebilir.

use crate::proto::Msg;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

/// Öbür PC'nin ekranı hangi tarafta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Klavye ve fare bu PC'de.
    Local,
    /// Bu PC'nin klavye ve faresi öbür PC'yi kullanıyor.
    Remote { px: i32, py: i32 },
    /// Öbür PC bu PC'yi kullanıyor.
    Controlled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Send(Msg),
    /// İmleci gizle ve ekranın ortasına park et.
    Park { x: i32, y: i32 },
    Unpark,
    MoveCursor { x: i32, y: i32 },
    /// Park yerinden kayan imleci sessizce yerine koy.
    Hold { x: i32, y: i32 },
    /// Button, Wheel veya Key.
    Inject(Msg),
    /// Fareyle taşınan pencereyi öbür PC'ye geçir.
    Carry,
}

pub struct Engine {
    pub mode: Mode,
    pub screen: Rect,
    side: Side,
    connected: bool,
    /// Bu PC'de basılı tutulan fiziksel tuşlar.
    local_btns: u8,
    local_keys: HashSet<(u16, bool)>,
    /// Öbür PC'ye basılı olarak gönderilenler.
    sent_btns: u8,
    sent_keys: HashSet<(u16, bool)>,
    /// Öbür PC'nin burada basılı tuttukları.
    held_btns: u8,
    held_keys: HashSet<(u16, u16, bool)>,
    /// Fare şu an bir pencereyi başlığından tutup taşıyor mu?
    pub dragging: Box<dyn Fn() -> bool>,
    /// Taşınan pencereyle kenara ne kadar bastırıldı (piksel).
    pub push: i32,
    /// İmlecin bir önceki park yeri; yoldaki hareketler ona göre hesaplanmış olabilir.
    before: Option<(i32, i32)>,
    /// Geri dönüldü: eski park yeri, imlecin konduğu yer ve üstünden geçen kontrol sayısı.
    landed: Option<((i32, i32), (i32, i32), u8)>,
    /// İmleç kaç kontroldür park yerinde değil.
    astray: u8,
}

/// Pencere bu kadar bastırılınca geçer. Kenara yaslama (yarım ekran) bozulmasın diye.
pub const PUSH: i32 = 90;

const SC_CTRL: u16 = 0x1d;
const SC_ALT: u16 = 0x38;
const VK_HOME: u16 = 0x24;

impl Engine {
    pub fn new(side: Side, screen: Rect) -> Self {
        Engine {
            mode: Mode::Local,
            screen,
            side,
            connected: false,
            local_btns: 0,
            local_keys: HashSet::new(),
            sent_btns: 0,
            sent_keys: HashSet::new(),
            held_btns: 0,
            held_keys: HashSet::new(),
            dragging: Box::new(|| false),
            push: 0,
            before: None,
            landed: None,
            astray: 0,
        }
    }

    /// Pencere taşınırken kenara bastırma. Yeterince bastırıldıysa `true`.
    fn pressed(&mut self, x: i32) -> bool {
        let over = match self.side {
            Side::Left => self.screen.l - x,
            Side::Right => x - (self.screen.r - 1),
        };
        if over < -3 || !self.connected || !(self.dragging)() {
            self.push = 0;
            return false;
        }
        self.push += over.max(0);
        if self.push < PUSH {
            return false;
        }
        self.push = 0;
        true
    }

    /// İmleç park yerinden bilerek oynatıldı (öbür ekrandaki pencere kullanılıyor).
    pub fn parked_at(&mut self, x: i32, y: i32) {
        if let Mode::Remote { px, py } = self.mode {
            self.before = Some((px, py));
            self.mode = Mode::Remote { px: x, py: y };
        }
    }

    /// İmleci yeniden ortaya park eder.
    pub fn park(&mut self) -> Vec<Action> {
        let (x, y) = ((self.screen.l + self.screen.r) / 2, (self.screen.t + self.screen.b) / 2);
        match self.mode {
            Mode::Remote { px, py } if (px, py) != (x, y) => {
                self.parked_at(x, y);
                vec![Action::Park { x, y }]
            }
            _ => vec![],
        }
    }

    fn beyond(&self, x: i32) -> bool {
        match self.side {
            Side::Left => x < self.screen.l,
            Side::Right => x >= self.screen.r,
        }
    }

    fn edge_point(&self, y: u16) -> (i32, i32) {
        let s = self.screen;
        let x = match self.side {
            Side::Left => s.l + 1,
            Side::Right => s.r - 2,
        };
        let h = (s.b - s.t - 1).max(0) as i64;
        (x, s.t + ((y as i64 * h + 32767) / 65535) as i32)
    }

    fn y_frac(&self, y: i32) -> u16 {
        let s = self.screen;
        let h = (s.b - s.t - 1).max(1) as i64;
        (((y.clamp(s.t, s.b - 1) - s.t) as i64 * 65535 + h / 2) / h) as u16
    }

    fn release_held(&mut self, out: &mut Vec<Action>) {
        for btn in 0..5 {
            if self.held_btns & (1 << btn) != 0 {
                out.push(Action::Inject(Msg::Button { btn, down: false }));
            }
        }
        self.held_btns = 0;
        for (vk, scan, ext) in self.held_keys.drain() {
            out.push(Action::Inject(Msg::Key { vk, scan, ext, down: false }));
        }
    }

    fn stop_remote(&mut self, out: &mut Vec<Action>) {
        self.mode = Mode::Local;
        self.sent_btns = 0;
        self.sent_keys.clear();
        out.push(Action::Unpark);
    }

    pub fn set_connected(&mut self, up: bool) -> Vec<Action> {
        let mut out = Vec::new();
        self.connected = up;
        match self.mode {
            Mode::Remote { .. } => self.stop_remote(&mut out),
            Mode::Controlled => {
                self.mode = Mode::Local;
                self.release_held(&mut out);
            }
            Mode::Local => {}
        }
        out
    }

    /// Fiziksel fare hareketi. `(yut, yapılacaklar)` döner.
    pub fn mouse_move(&mut self, x: i32, y: i32, blocked: impl FnOnce() -> bool) -> (bool, Vec<Action>) {
        if let Mode::Remote { px, py } = self.mode {
            let far = |p: (i32, i32)| (x - p.0).abs() + (y - p.1).abs();
            let from = self.before.filter(|b| far(*b) < far((px, py))).unwrap_or((px, py));
            let (dx, dy) = (x - from.0, y - from.1);
            let out = if dx != 0 || dy != 0 { vec![Action::Send(Msg::Move { dx, dy })] } else { vec![] };
            return (true, out);
        }
        // Dönüşten önce, park yerine göre hesaplanmış hareket imleci ortaya atmasın.
        if let Some((from, to, _)) = self.landed.take() {
            let far = |p: (i32, i32)| (x - p.0).abs() + (y - p.1).abs();
            if far(from) < far(to) {
                let s = self.screen;
                let x = (to.0 + x - from.0).clamp(s.l, s.r - 1);
                let y = (to.1 + y - from.1).clamp(s.t, s.b - 1);
                self.landed = Some((from, (x, y), 0));
                return (true, vec![Action::MoveCursor { x, y }]);
            }
        }
        let carry = self.local_btns == 1 && self.pressed(x);
        if !self.connected || (self.local_btns != 0 && !carry) || !self.beyond(x) || blocked() {
            return (false, vec![]);
        }
        let mut out = Vec::new();
        if carry {
            out.push(Action::Carry);
        }
        self.release_held(&mut out);
        let (px, py) = ((self.screen.l + self.screen.r) / 2, (self.screen.t + self.screen.b) / 2);
        self.mode = Mode::Remote { px, py };
        // Yoldaki hareketler hâlâ kenara göre hesaplanmış olabilir.
        let s = self.screen;
        self.before = Some((x.clamp(s.l, s.r - 1), y.clamp(s.t, s.b - 1)));
        self.astray = 0;
        out.push(Action::Send(Msg::Enter { y: self.y_frac(y) }));
        out.push(Action::Park { x: px, y: py });
        (true, out)
    }

    pub fn mouse_button(&mut self, btn: u8, down: bool) -> (bool, Vec<Action>) {
        let bit = 1u8 << btn;
        self.push = 0;
        if let Mode::Remote { .. } = self.mode {
            if !down && self.local_btns & bit != 0 {
                self.local_btns &= !bit;
                return (false, vec![]);
            }
            if down {
                self.sent_btns |= bit;
            } else {
                self.sent_btns &= !bit;
            }
            return (true, vec![Action::Send(Msg::Button { btn, down })]);
        }
        if down {
            self.local_btns |= bit;
        } else {
            self.local_btns &= !bit;
        }
        (false, vec![])
    }

    pub fn wheel(&mut self, delta: i16, horizontal: bool) -> (bool, Vec<Action>) {
        match self.mode {
            Mode::Remote { .. } => (true, vec![Action::Send(Msg::Wheel { delta, horizontal })]),
            _ => (false, vec![]),
        }
    }

    pub fn key(&mut self, vk: u16, scan: u16, ext: bool, down: bool) -> (bool, Vec<Action>) {
        let id = (scan, ext);
        if !matches!(self.mode, Mode::Remote { .. }) {
            if down {
                self.local_keys.insert(id);
            } else {
                self.local_keys.remove(&id);
            }
            return (false, vec![]);
        }
        // Geçişten önce burada basılmış tuş burada bırakılmalı, yoksa takılı kalır.
        if self.local_keys.contains(&id) {
            if down {
                return (true, vec![]);
            }
            self.local_keys.remove(&id);
            return (false, vec![]);
        }
        let held = |k: u16| self.sent_keys.contains(&(k, false)) || self.sent_keys.contains(&(k, true));
        // Ctrl+Alt+Home: acil geri dönüş.
        if down && vk == VK_HOME && held(SC_CTRL) && held(SC_ALT) {
            return (true, self.force_local());
        }
        // AltGr'nin yapay Ctrl'ü; öbür PC bunu kendisi üretir.
        if scan > 0xff {
            return (true, vec![]);
        }
        if down {
            self.sent_keys.insert(id);
        } else {
            self.sent_keys.remove(&id);
        }
        (true, vec![Action::Send(Msg::Key { vk, scan, ext, down })])
    }

    pub fn force_local(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        if let Mode::Remote { .. } = self.mode {
            out.push(Action::Send(Msg::Release));
            self.stop_remote(&mut out);
        }
        out
    }

    /// Düzenli kontrol. İmleç park yerinden oynadıysa (yönetici penceresi, kilit
    /// ekranı gibi bizim göremediğimiz bir durum) kontrol bu PC'ye döner.
    pub fn tick(&mut self, cursor: Option<(i32, i32)>) -> Vec<Action> {
        if let Mode::Remote { px, py } = self.mode {
            let parked = cursor.is_some_and(|(x, y)| (x - px).abs() <= 3 && (y - py).abs() <= 3);
            if parked {
                self.astray = 0;
            } else if cursor.is_some() && self.astray < 3 {
                // Bilgisayar yoğunken tek bir hareket kaçabilir; hemen vazgeçme.
                self.astray += 1;
                return vec![Action::Hold { x: px, y: py }];
            } else {
                return self.force_local();
            }
        }
        self.landed = self.landed.and_then(|(a, b, n)| (n < 2).then_some((a, b, n + 1)));
        vec![]
    }

    /// Öbür PC'den gelen mesaj. `cursor`: imlecin şu anki yeri.
    pub fn on_msg(&mut self, m: Msg, cursor: Option<(i32, i32)>) -> Vec<Action> {
        let mut out = Vec::new();
        match (m, self.mode) {
            (Msg::Enter { y }, mode) => {
                if let Mode::Remote { .. } = mode {
                    self.stop_remote(&mut out);
                }
                self.release_held(&mut out);
                self.landed = None;
                self.mode = Mode::Controlled;
                let (x, y) = self.edge_point(y);
                out.push(Action::MoveCursor { x, y });
            }
            (Msg::Leave { y }, Mode::Remote { px, py }) => {
                // Önce yerine koy, sonra göster: ortada bir an bile görünmesin.
                let (x, y) = self.edge_point(y);
                out.push(Action::MoveCursor { x, y });
                self.stop_remote(&mut out);
                self.landed = Some(((px, py), (x, y), 0));
            }
            (Msg::Release, Mode::Controlled) => {
                self.mode = Mode::Local;
                self.release_held(&mut out);
            }
            (Msg::Move { dx, dy }, Mode::Controlled) => {
                let Some((cx, cy)) = cursor else { return out };
                let (x, y) = (cx.saturating_add(dx), cy.saturating_add(dy));
                let carry = self.held_btns == 1 && self.pressed(x);
                if (self.held_btns == 0 || carry) && self.beyond(x) {
                    if carry {
                        out.push(Action::Carry);
                    }
                    self.mode = Mode::Local;
                    self.release_held(&mut out);
                    out.push(Action::Send(Msg::Leave { y: self.y_frac(y) }));
                } else {
                    let s = self.screen;
                    out.push(Action::MoveCursor { x: x.clamp(s.l, s.r - 1), y: y.clamp(s.t, s.b - 1) });
                }
            }
            (Msg::Button { btn, down }, Mode::Controlled) => {
                self.push = 0;
                if down {
                    self.held_btns |= 1 << btn;
                } else {
                    self.held_btns &= !(1 << btn);
                }
                out.push(Action::Inject(m));
            }
            (Msg::Key { vk, scan, ext, down }, Mode::Controlled) => {
                if down {
                    self.held_keys.insert((vk, scan, ext));
                } else {
                    self.held_keys.remove(&(vk, scan, ext));
                }
                out.push(Action::Inject(m));
            }
            (Msg::Wheel { .. }, Mode::Controlled) => out.push(Action::Inject(m)),
            _ => {}
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Rect = Rect { l: 0, t: 0, r: 1920, b: 1080 };

    fn main_pc() -> Engine {
        let mut e = Engine::new(Side::Left, S);
        e.set_connected(true);
        e
    }
    fn other_pc() -> Engine {
        let mut e = Engine::new(Side::Right, S);
        e.set_connected(true);
        e
    }
    fn cross(e: &mut Engine, x: i32) {
        assert!(e.mouse_move(x, 540, || false).0);
        assert!(matches!(e.mode, Mode::Remote { .. }));
    }

    #[test]
    fn crosses_only_on_the_right_side() {
        let mut e = main_pc();
        assert!(!e.mouse_move(0, 5, || false).0, "kenara değmek yetmez");
        assert!(!e.mouse_move(1925, 5, || false).0, "yanlış taraf");
        cross(&mut e, -1);
        let mut o = other_pc();
        assert!(!o.mouse_move(-3, 5, || false).0);
        cross(&mut o, 1920);
    }

    #[test]
    fn does_not_cross_when_it_should_not() {
        let mut e = Engine::new(Side::Left, S);
        assert!(!e.mouse_move(-1, 5, || false).0, "bağlantı yok");
        let mut e = main_pc();
        assert!(!e.mouse_move(-1, 5, || true).0, "tam ekran oyun");
        e.mouse_button(0, true);
        assert!(!e.mouse_move(-1, 5, || false).0, "sürükleme sırasında");
        e.mouse_button(0, false);
        cross(&mut e, -1);
    }

    #[test]
    fn window_crosses_only_when_pushed_hard() {
        let mut e = main_pc();
        e.dragging = Box::new(|| true);
        e.mouse_button(0, true);
        assert!(!e.mouse_move(-40, 5, || false).0, "az bastırma: kenara yaslama");
        assert_eq!(e.push, 40);
        e.mouse_move(200, 5, || false);
        assert_eq!(e.push, 0, "vazgeçti");
        e.mouse_move(-50, 5, || false);
        let (swallow, acts) = e.mouse_move(-50, 5, || false);
        assert!(swallow && acts[0] == Action::Carry);
        // Düğme burada basılmıştı, bırakılması da burada kalır.
        assert_eq!(e.mouse_button(0, false), (false, vec![]));
    }

    #[test]
    fn window_dragged_from_the_other_pc_goes_back() {
        let mut b = main_pc();
        b.dragging = Box::new(|| true);
        b.on_msg(Msg::Enter { y: 0 }, None);
        b.on_msg(Msg::Button { btn: 0, down: true }, None);
        b.on_msg(Msg::Move { dx: -60, dy: 0 }, Some((0, 5)));
        let acts = b.on_msg(Msg::Move { dx: -60, dy: 0 }, Some((0, 5)));
        assert_eq!(acts[0], Action::Carry);
        assert!(acts.contains(&Action::Inject(Msg::Button { btn: 0, down: false })));
        assert!(matches!(acts.last(), Some(Action::Send(Msg::Leave { .. }))));
    }

    #[test]
    fn moving_the_parked_cursor_loses_no_motion() {
        let mut e = main_pc();
        cross(&mut e, -1);
        e.parked_at(300, 300);
        let step = |dx, dy| vec![Action::Send(Msg::Move { dx, dy })];
        assert_eq!(e.mouse_move(304, 298, || false).1, step(4, -2));
        assert_eq!(e.mouse_move(963, 541, || false).1, step(3, 1), "yoldaki eski hareket");
        assert_eq!(e.park(), vec![Action::Park { x: 960, y: 540 }]);
        assert!(e.park().is_empty());
    }

    #[test]
    fn full_trip_there_and_back() {
        let (mut a, mut b) = (other_pc(), main_pc()); // a: sol PC, b: bu PC
        let (_, acts) = a.mouse_move(1921, 1079, || false);
        let Action::Send(enter) = acts[0] else { panic!() };
        assert_eq!(b.on_msg(enter, None), vec![Action::MoveCursor { x: 1, y: 1079 }]);
        assert_eq!(b.mode, Mode::Controlled);

        let (_, acts) = a.mouse_move(970, 530, || false);
        assert_eq!(acts, vec![Action::Send(Msg::Move { dx: 10, dy: -10 })]);
        assert_eq!(
            b.on_msg(Msg::Move { dx: 10, dy: -10 }, Some((1, 1079))),
            vec![Action::MoveCursor { x: 11, y: 1069 }]
        );

        let back = b.on_msg(Msg::Move { dx: -20, dy: 0 }, Some((11, 0)));
        assert_eq!(back, vec![Action::Send(Msg::Leave { y: 0 })]);
        assert_eq!(b.mode, Mode::Local);
        let acts = a.on_msg(Msg::Leave { y: 0 }, None);
        assert_eq!(acts, vec![Action::MoveCursor { x: 1918, y: 0 }, Action::Unpark]);
        assert_eq!(a.mode, Mode::Local);
    }

    #[test]
    fn height_survives_the_trip() {
        let e = main_pc();
        for y in 0..1080 {
            assert_eq!(e.edge_point(e.y_frac(y)).1, y);
        }
    }

    #[test]
    fn disconnect_never_leaves_things_stuck() {
        let mut e = main_pc();
        cross(&mut e, -1);
        assert_eq!(e.set_connected(false), vec![Action::Unpark]);
        assert_eq!(e.mode, Mode::Local);

        let mut e = main_pc();
        e.on_msg(Msg::Enter { y: 0 }, None);
        let k = Msg::Key { vk: 0x10, scan: 0x2a, ext: false, down: true };
        e.on_msg(k, None);
        e.on_msg(Msg::Button { btn: 0, down: true }, None);
        let acts = e.set_connected(false);
        assert!(acts.contains(&Action::Inject(Msg::Button { btn: 0, down: false })));
        assert!(acts.contains(&Action::Inject(Msg::Key { vk: 0x10, scan: 0x2a, ext: false, down: false })));
    }

    #[test]
    fn key_held_before_crossing_is_released_here() {
        let mut e = main_pc();
        assert!(!e.key(0x10, 0x2a, false, true).0);
        cross(&mut e, -1);
        assert_eq!(e.key(0x10, 0x2a, false, false), (false, vec![]));
        let (swallow, acts) = e.key(0x41, 0x1e, false, true);
        assert!(swallow && acts.len() == 1);
    }

    #[test]
    fn emergency_hotkey_and_lost_cursor_return_control() {
        let mut e = main_pc();
        cross(&mut e, -1);
        e.key(0x11, SC_CTRL, false, true);
        e.key(0x12, SC_ALT, false, true);
        let (_, acts) = e.key(VK_HOME, 0x47, true, true);
        assert_eq!(acts, vec![Action::Send(Msg::Release), Action::Unpark]);

        cross(&mut e, -1);
        assert!(e.tick(Some((960, 540))).is_empty());
        assert_eq!(e.tick(Some((980, 540))), vec![Action::Hold { x: 960, y: 540 }], "tek kayma bırakmaz");
        assert!(e.tick(Some((960, 540))).is_empty());
        for _ in 0..3 {
            e.tick(Some((980, 540)));
        }
        assert!(matches!(e.mode, Mode::Remote { .. }));
        e.tick(Some((980, 540)));
        assert_eq!(e.mode, Mode::Local, "sürekli kayıyorsa bırakır");

        cross(&mut e, -1);
        assert!(!e.tick(None).is_empty());
        assert_eq!(e.mode, Mode::Local);
    }

    #[test]
    fn motion_on_the_way_does_not_jump_when_leaving() {
        let mut e = main_pc();
        cross(&mut e, -1);
        // İmleç park edilmeden önce hesaplanmış hareket: kenara göredir, ortaya göre değil.
        let (swallow, acts) = e.mouse_move(-6, 543, || false);
        assert!(swallow);
        assert_eq!(acts, vec![Action::Send(Msg::Move { dx: -6, dy: 3 })]);
    }

    #[test]
    fn motion_on_the_way_does_not_jump_when_coming_back() {
        let mut e = main_pc();
        cross(&mut e, -1);
        e.on_msg(Msg::Leave { y: 0 }, None);
        // Ortadaki park yerine göre hesaplanmış hareket imleci ortaya götürmemeli.
        let (swallow, acts) = e.mouse_move(965, 544, || false);
        assert!(swallow);
        assert_eq!(acts, vec![Action::MoveCursor { x: 6, y: 4 }]);
        assert!(!e.mouse_move(9, 6, || false).0, "yeni hareket olağan");
    }

    #[test]
    fn local_user_can_take_over() {
        let (mut a, mut b) = (other_pc(), main_pc());
        cross(&mut a, 1920);
        b.on_msg(Msg::Enter { y: 0 }, None);
        cross(&mut b, -1); // b'nin kendi faresi a'ya geçti
        let acts = a.on_msg(Msg::Enter { y: 0 }, None);
        assert_eq!(acts[0], Action::Unpark);
        assert_eq!(a.mode, Mode::Controlled);
    }

    #[test]
    fn dragging_does_not_leave_screen() {
        let mut b = main_pc();
        b.on_msg(Msg::Enter { y: 0 }, None);
        b.on_msg(Msg::Button { btn: 0, down: true }, None);
        assert_eq!(
            b.on_msg(Msg::Move { dx: -50, dy: 0 }, Some((1, 5))),
            vec![Action::MoveCursor { x: 0, y: 5 }]
        );
        assert_eq!(b.mode, Mode::Controlled);
    }
}
