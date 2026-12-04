//! Lista os monitores deste PC (posição e tamanho), relativos ao canto
//! superior esquerdo da área total.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Monitor {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Move p/ origem (0,0) = canto superior esquerdo da união.
pub fn normalize(mut mons: Vec<Monitor>) -> Vec<Monitor> {
    let x0 = mons.iter().map(|m| m.x).min().unwrap_or(0);
    let y0 = mons.iter().map(|m| m.y).min().unwrap_or(0);
    for m in &mut mons {
        m.x -= x0;
        m.y -= y0;
    }
    mons.sort_by_key(|m| (m.y, m.x));
    mons
}

/// Tamanho da área total.
pub fn bounds(mons: &[Monitor]) -> (u32, u32) {
    let w = mons.iter().map(|m| m.x + m.w as i32).max().unwrap_or(0);
    let h = mons.iter().map(|m| m.y + m.h as i32).max().unwrap_or(0);
    (w.max(0) as u32, h.max(0) as u32)
}

#[cfg(target_os = "linux")]
pub fn detect() -> Vec<Monitor> {
    let Ok(out) = std::process::Command::new("xrandr").arg("--current").output() else { return Vec::new() };
    normalize(parse_xrandr(&String::from_utf8_lossy(&out.stdout)))
}

/// Linhas `NOME connected [primary] WxH+X+Y ...`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_xrandr(s: &str) -> Vec<Monitor> {
    s.lines()
        .filter(|l| l.contains(" connected"))
        .filter_map(|l| {
            let geo = l.split_whitespace().find(|t| t.contains('x') && t.contains('+'))?;
            let (wh, rest) = geo.split_once('+')?;
            let (x, y) = rest.split_once('+')?;
            let (w, h) = wh.split_once('x')?;
            Some(Monitor { x: x.parse().ok()?, y: y.parse().ok()?, w: w.parse().ok()?, h: h.parse().ok()? })
        })
        .collect()
}

#[cfg(windows)]
pub fn detect() -> Vec<Monitor> {
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
    use windows::core::BOOL;

    unsafe extern "system" fn cb(_m: HMONITOR, _dc: HDC, r: *mut RECT, data: LPARAM) -> BOOL {
        let v = unsafe { &mut *(data.0 as *mut Vec<Monitor>) };
        let r = unsafe { &*r };
        v.push(Monitor { x: r.left, y: r.top, w: (r.right - r.left) as u32, h: (r.bottom - r.top) as u32 });
        BOOL(1)
    }
    crate::win_util::dpi_aware();
    let mut v: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    normalize(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xrandr_two_monitors() {
        let s = "Screen 0: minimum 16 x 16, current 3840 x 1080, maximum 32767 x 32767\n\
                 HDMI-1 connected primary 1920x1080+1920+0 (normal left inverted right x axis y axis) 480mm x 270mm\n\
                 eDP-1 connected 1920x1080+0+0 (normal left inverted right x axis y axis) 340mm x 190mm\n\
                 DP-2 disconnected (normal left inverted right x axis y axis)\n";
        let m = normalize(parse_xrandr(s));
        assert_eq!(m, vec![Monitor { x: 0, y: 0, w: 1920, h: 1080 }, Monitor { x: 1920, y: 0, w: 1920, h: 1080 }]);
        assert_eq!(bounds(&m), (3840, 1080));
    }

    #[test]
    fn normalize_negative_origin() {
        let m = normalize(vec![Monitor { x: -1920, y: -200, w: 1920, h: 1080 }, Monitor { x: 0, y: 0, w: 2560, h: 1440 }]);
        assert_eq!(m[0], Monitor { x: 0, y: 0, w: 1920, h: 1080 });
        assert_eq!(bounds(&m), (4480, 1640));
    }
}
