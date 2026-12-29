//! İki PC arasında giden mesajlar. Bir çerçevede birden çok mesaj olabilir.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg {
    Ping,
    /// Fare karşı ekrana geçti. `y`: kenardaki yükseklik (0..=65535).
    Enter { y: u16 },
    /// Kontrol edilen taraf: fare geri döndü.
    Leave { y: u16 },
    /// Kontrol eden taraf kontrolü bıraktı.
    Release,
    Move { dx: i32, dy: i32 },
    /// 0 sol, 1 sağ, 2 orta, 3 ve 4 yan tuşlar.
    Button { btn: u8, down: bool },
    Wheel { delta: i16, horizontal: bool },
    Key { vk: u16, scan: u16, ext: bool, down: bool },
    /// Bağlantı başından beri toplam hareket. Kaybolan paketi bir sonraki telafi eder.
    /// `heard`: karşı tarafın hızlı paketleri buraya ulaşıyor.
    Pos { seq: u32, x: i32, y: i32, heard: bool },
    /// Hızlı (UDP) kanal için bu taraftaki port.
    UdpPort { port: u16 },
    /// Arkasındaki mesajın sırası ve o andaki toplam hareket. Tıklama ve tuşlar iki
    /// yoldan birden gider; ilk gelen uygulanır, ikincisi sıradan anlaşılıp atılır.
    Mark { n: u32, seq: u32, x: i32, y: i32 },
    /// Buraya kadar olan sıralı mesajlar uygulandı.
    Ack { n: u32 },
    /// Yalnızca program içinde: gönderilecek pano yazısı hazır. Ağa yazılmaz.
    ClipReady,
}

impl Msg {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Msg::Ping => out.push(0),
            Msg::ClipReady => {}
            Msg::Enter { y } => {
                out.push(1);
                out.extend(y.to_le_bytes());
            }
            Msg::Leave { y } => {
                out.push(2);
                out.extend(y.to_le_bytes());
            }
            Msg::Release => out.push(3),
            Msg::Move { dx, dy } => {
                out.push(4);
                out.extend(dx.to_le_bytes());
                out.extend(dy.to_le_bytes());
            }
            Msg::Button { btn, down } => out.extend([5, btn, down as u8]),
            Msg::Wheel { delta, horizontal } => {
                out.push(6);
                out.extend(delta.to_le_bytes());
                out.push(horizontal as u8);
            }
            Msg::Key { vk, scan, ext, down } => {
                out.push(7);
                out.extend(vk.to_le_bytes());
                out.extend(scan.to_le_bytes());
                out.extend([ext as u8, down as u8]);
            }
            Msg::Pos { seq, x, y, heard } => {
                out.push(8);
                out.extend(seq.to_le_bytes());
                out.extend(x.to_le_bytes());
                out.extend(y.to_le_bytes());
                out.push(heard as u8);
            }
            Msg::UdpPort { port } => {
                out.push(9);
                out.extend(port.to_le_bytes());
            }
            Msg::Mark { n, seq, x, y } => {
                out.push(10);
                out.extend(n.to_le_bytes());
                out.extend(seq.to_le_bytes());
                out.extend(x.to_le_bytes());
                out.extend(y.to_le_bytes());
            }
            Msg::Ack { n } => {
                out.push(11);
                out.extend(n.to_le_bytes());
            }
        }
    }
}

/// Bozuk veya tanınmayan veri gelirse `None` döner.
pub fn decode_all(mut b: &[u8]) -> Option<Vec<Msg>> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        if b.len() < n {
            return None;
        }
        let (head, tail) = b.split_at(n);
        *b = tail;
        Some(head)
    }
    fn u16_(b: &mut &[u8]) -> Option<u16> {
        Some(u16::from_le_bytes(take(b, 2)?.try_into().ok()?))
    }
    fn i32_(b: &mut &[u8]) -> Option<i32> {
        Some(i32::from_le_bytes(take(b, 4)?.try_into().ok()?))
    }
    fn u8_(b: &mut &[u8]) -> Option<u8> {
        Some(take(b, 1)?[0])
    }

    let mut out = Vec::new();
    while !b.is_empty() {
        let m = match u8_(&mut b)? {
            0 => Msg::Ping,
            1 => Msg::Enter { y: u16_(&mut b)? },
            2 => Msg::Leave { y: u16_(&mut b)? },
            3 => Msg::Release,
            4 => Msg::Move { dx: i32_(&mut b)?, dy: i32_(&mut b)? },
            5 => {
                let btn = u8_(&mut b)?;
                if btn > 4 {
                    return None;
                }
                Msg::Button { btn, down: u8_(&mut b)? != 0 }
            }
            6 => Msg::Wheel { delta: u16_(&mut b)? as i16, horizontal: u8_(&mut b)? != 0 },
            7 => Msg::Key {
                vk: u16_(&mut b)?,
                scan: u16_(&mut b)?,
                ext: u8_(&mut b)? != 0,
                down: u8_(&mut b)? != 0,
            },
            8 => Msg::Pos {
                seq: i32_(&mut b)? as u32,
                x: i32_(&mut b)?,
                y: i32_(&mut b)?,
                heard: u8_(&mut b)? != 0,
            },
            9 => Msg::UdpPort { port: u16_(&mut b)? },
            10 => Msg::Mark {
                n: i32_(&mut b)? as u32,
                seq: i32_(&mut b)? as u32,
                x: i32_(&mut b)?,
                y: i32_(&mut b)?,
            },
            11 => Msg::Ack { n: i32_(&mut b)? as u32 },
            _ => return None,
        };
        out.push(m);
    }
    Some(out)
}

/// Sıraya giren mesajı ekler; arka arkaya gelen fare hareketlerini birleştirir.
pub fn push_coalesced(batch: &mut Vec<Msg>, m: Msg) {
    if let (Some(Msg::Move { dx, dy }), Msg::Move { dx: a, dy: b }) = (batch.last_mut(), m) {
        *dx = dx.saturating_add(a);
        *dy = dy.saturating_add(b);
        return;
    }
    batch.push(m);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let all = vec![
            Msg::Ping,
            Msg::Enter { y: 65535 },
            Msg::Leave { y: 7 },
            Msg::Release,
            Msg::Move { dx: -5, dy: 900 },
            Msg::Button { btn: 4, down: true },
            Msg::Wheel { delta: -120, horizontal: true },
            Msg::Key { vk: 0x41, scan: 0x1e, ext: false, down: true },
            Msg::Pos { seq: u32::MAX, x: i32::MIN, y: 3, heard: true },
            Msg::UdpPort { port: 50000 },
            Msg::Mark { n: 7, seq: 9, x: -4, y: 5 },
            Msg::Ack { n: 7 },
        ];
        let mut b = Vec::new();
        all.iter().for_each(|m| m.encode(&mut b));
        assert_eq!(decode_all(&b).unwrap(), all);
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode_all(&[99]).is_none());
        assert!(decode_all(&[4, 1, 2]).is_none());
        assert!(decode_all(&[5, 9, 1]).is_none());
    }

    #[test]
    fn coalesces_only_adjacent_moves() {
        let mut v = Vec::new();
        push_coalesced(&mut v, Msg::Move { dx: 1, dy: 2 });
        push_coalesced(&mut v, Msg::Move { dx: 3, dy: -1 });
        push_coalesced(&mut v, Msg::Button { btn: 0, down: true });
        push_coalesced(&mut v, Msg::Move { dx: 1, dy: 1 });
        assert_eq!(
            v,
            vec![
                Msg::Move { dx: 4, dy: 1 },
                Msg::Button { btn: 0, down: true },
                Msg::Move { dx: 1, dy: 1 }
            ]
        );
    }
}
