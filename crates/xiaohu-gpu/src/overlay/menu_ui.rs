//! Xiaohu v3.0 Modern Glass Settings Menu Renderer (`MenuView`).
//!
//! Renders the structured F1/F10 settings overlay into an alpha-blended RGBA
//! [`Picture`] using proportional Windows GDI typography (`Segoe UI` with
//! automatic CJK fallback) and subpixel-antialiased SDF vector icons, glass
//! cards, glowing emerald/slate toggle switches, dropdown pills, and keycaps.

use super::font::{self, TextRun, Weight};
use super::{Canvas, Picture, lerp_u8, sd_round_rect};

/// Crisp vector icon drawn via subpixel-antialiased SDF primitives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuIcon {
    Monitor,
    Eye,
    Cube,
    Spark,
    Sun,
    Layers,
    Bolt,
    StarGear,
    Gauge,
    Wave,
    Fullscreen,
    FpsBadge,
    Bars,
    Globe,
    Mouse,
    Keyboard,
    Gamepad,
    KeyList,
    Restart,
    Power,
    Reset,
    Export,
    Import,
    Close,
}

/// One category tab in the left sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarTab {
    pub icon: MenuIcon,
    pub line1: String,
    pub line2: Option<String>,
    pub active: bool,
}

/// Right-hand widget rendered for a selectable row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowControl {
    /// Wide rounded dropdown box (`Default ⌄` when unselected, `< Balanced >` when selected).
    Choice {
        value: String,
        live: bool,
        amber_dot: bool,
    },
    /// Glowing emerald (ON) or recessed slate (OFF) toggle switch aligned to the control column.
    Toggle {
        on: bool,
        state_label: String,
        live: bool,
        amber_dot: bool,
    },
    /// Wide amber-framed action button (`Enter Opens`, `Enter Applies`, `Press Again`, etc.).
    Action {
        badge: String,
        confirming: bool,
    },
}

/// One visible row in the right scrollable settings list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuRow {
    Section {
        icon: MenuIcon,
        title: String,
    },
    Item {
        icon: MenuIcon,
        label: String,
        selected: bool,
        control: RowControl,
    },
}

/// Complete structured snapshot of the Xiaohu F1/F10 settings menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuView {
    pub brand: String,
    pub title: String,
    pub close_keys: String,
    pub close_label: String,
    pub page_badge: Option<String>,
    pub current_index: usize,
    pub total_items: usize,
    pub tabs: Vec<SidebarTab>,
    pub rows: Vec<MenuRow>,
    pub scroll_top: usize,
    pub visible_rows: usize,
    pub total_rows: usize,
    pub info_text: String,
    pub info_amber: bool,
    pub footer_move: (String, String),
    pub footer_change: (String, String),
    pub footer_apply: (String, String, String),
    pub footer_close: (String, String),
}

// Logical inner canvas matches the ~1.356 aspect ratio of the target design.
const PANEL_W: f32 = 1120.0;
const PANEL_H: f32 = 826.0;
const HALO_PAD: f32 = 10.0;
const TOTAL_W: f32 = PANEL_W + 2.0 * HALO_PAD;
const TOTAL_H: f32 = PANEL_H + 2.0 * HALO_PAD;

// Vertical bands (relative to panel top-left).
const HEADER_H: f32 = 58.0;
const SUBBAR_Y1: f32 = 96.0;
const BODY_Y1: f32 = 700.0;
const INFO_Y0: f32 = 708.0;
const INFO_Y1: f32 = 768.0;
const FOOTER_CY: f32 = 797.0;

// Horizontal columns (relative to panel top-left).
const SIDEBAR_W: f32 = 182.0;
const ROW_CARD_X0: f32 = 198.0;
const ROW_CARD_X1: f32 = 1092.0;
const ROW_ICON_CX: f32 = 216.0;
const ROW_LABEL_X: f32 = 234.0;
const CTRL_X0: f32 = 752.0;
const CTRL_X1: f32 = 1086.0;
const SCROLL_X0: f32 = 1110.0;
const SCROLL_W: f32 = 3.5;

/// Computes the native raster scale factor for a target back buffer `(width, height)`.
pub(super) fn menu_scale(back_w: u32, back_h: u32) -> f32 {
    if back_w == 0 || back_h == 0 {
        return 1.0;
    }
    let base = if back_h <= 800 {
        (back_h as f32 * 0.90) / TOTAL_H
    } else {
        back_h as f32 / 1080.0
    };
    let max_fit = ((back_w as f32 * 0.94) / TOTAL_W).min((back_h as f32 * 0.94) / TOTAL_H);
    base.min(max_fit).clamp(0.45, 3.0)
}

/// Rasterises `view` natively at the scaled resolution suitable for `(back_w, back_h)`.
pub(super) fn raster_menu(view: &MenuView, back_w: u32, back_h: u32) -> Picture {
    let s = menu_scale(back_w, back_h);
    raster_menu_at_scale(view, s)
}

/// Rasterises `view` at an explicit logical-to-pixel scale `s` (`1.0` = `1140 x 846`).
pub(super) fn raster_menu_at_scale(view: &MenuView, s: f32) -> Picture {
    let width = (TOTAL_W * s).round().max(1.0) as u32;
    let height = (TOTAL_H * s).round().max(1.0) as u32;
    let mut pixels = vec![[0u8; 4]; (width * height) as usize];
    let mut c = Canvas {
        pixels: &mut pixels,
        width: width as i32,
        height: height as i32,
    };

    let traditional_cjk = xiaohu_core::i18n::language() == "zh-TW";
    let ox = HALO_PAD * s;
    let oy = HALO_PAD * s;
    let px = |v: f32| ox + v * s;
    let py = |v: f32| oy + v * s;
    let sc = |v: f32| v * s;
    let fpx = |v: f32| (v * s).round().max(8.0) as u32;
    let one = s.round().max(1.0) as i32;

    // 1. Translucent obsidian-navy glass shell + subtle warm top rim + soft outer shadow.
    draw_menu_shell(&mut c, ox, oy, ox + PANEL_W * s, oy + PANEL_H * s, 11.0 * s, s);

    // 2. Top Header Bar (`y = 0..58`).
    let header_cy = py(HEADER_H * 0.5);
    c.draw_xiaohu_emblem(px(27.0), header_cy, s * 0.96);

    let title_h = fpx(20.5);
    let extra_1 = (1.0 * s).round() as i32;
    let mut hx = px(48.0).round() as i32;
    hx += draw_text_centered_y(
        &mut c,
        hx,
        header_cy,
        &view.brand,
        title_h,
        Weight::Bold,
        extra_1,
        traditional_cjk,
        [242, 191, 74],
        None,
    );
    hx += sc(8.0).round() as i32;
    hx += draw_text_centered_y(
        &mut c,
        hx,
        header_cy,
        "//",
        title_h,
        Weight::Regular,
        0,
        traditional_cjk,
        [108, 118, 140],
        None,
    );
    hx += sc(8.0).round() as i32;
    draw_text_centered_y(
        &mut c,
        hx,
        header_cy,
        &view.title,
        title_h,
        Weight::Regular,
        extra_1,
        traditional_cjk,
        [236, 241, 249],
        Some(px(890.0).round() as i32),
    );

    // Top-right close pill: `[ F1 / ESC / B   CLOSE ]`.
    let pill_h_px = fpx(12.5);
    let (ck_w, _) = font::measure_proportional(&view.close_keys, pill_h_px, Weight::SemiBold, 0, traditional_cjk);
    let (cl_w, _) = font::measure_proportional(&view.close_label, pill_h_px, Weight::Regular, 0, traditional_cjk);
    let pill_gap = sc(9.0).round() as u32;
    let pill_pad_x = sc(12.0).round() as u32;
    let pill_w = (ck_w + pill_gap + cl_w + pill_pad_x * 2) as f32;
    let pill_x1 = px(1104.0);
    let pill_x0 = pill_x1 - pill_w;
    let pill_y0 = header_cy - sc(14.5);
    let pill_y1 = header_cy + sc(14.5);
    c.round_rect(
        pill_x0,
        pill_y0,
        pill_x1,
        pill_y1,
        sc(5.5),
        [22, 26, 39, 232],
        sc(1.0).max(1.0),
        [56, 66, 88, 220],
    );
    let tx = (pill_x0 + pill_pad_x as f32).round() as i32;
    draw_text_centered_y(
        &mut c,
        tx,
        header_cy,
        &view.close_keys,
        pill_h_px,
        Weight::SemiBold,
        0,
        traditional_cjk,
        [236, 242, 250],
        None,
    );
    draw_text_centered_y(
        &mut c,
        tx + ck_w as i32 + pill_gap as i32,
        header_cy,
        &view.close_label,
        pill_h_px,
        Weight::Regular,
        0,
        traditional_cjk,
        [152, 162, 184],
        None,
    );

    // Header bottom divider.
    c.fill_rect(
        px(1.0).round() as i32,
        py(HEADER_H).round() as i32,
        px(PANEL_W - 1.0).round() as i32,
        py(HEADER_H).round() as i32 + one,
        [52, 60, 80, 175],
    );

    // 3. Sub-Header Status Strip (`y = 58..96`).
    let sub_cy = py((HEADER_H + SUBBAR_Y1) * 0.5);
    let sub_font = fpx(12.0);
    let mut sx = px(16.0).round() as i32;
    sx += draw_text_centered_y(
        &mut c,
        sx,
        sub_cy,
        "CHANGES AUTO-SAVE",
        sub_font,
        Weight::SemiBold,
        0,
        traditional_cjk,
        [174, 184, 204],
        None,
    );
    sx += sc(8.0).round() as i32;
    draw_mini_switch(&mut c, sx as f32, sub_cy, s);
    sx += sc(34.0).round() as i32;
    // Vertical hairline separator.
    let sep_h = sc(14.0).round() as i32;
    c.fill_rect(
        sx,
        sub_cy.round() as i32 - sep_h / 2,
        sx + one,
        sub_cy.round() as i32 + sep_h / 2,
        [78, 90, 116, 205],
    );
    sx += sc(14.0).round() as i32;
    // Glowing emerald dot + LIVE = INSTANT.
    c.glow_dot(sx as f32 + sc(3.5), sub_cy, sc(3.2), sc(5.5), [44, 214, 125, 255]);
    sx += sc(12.0).round() as i32;
    sx += draw_text_centered_y(
        &mut c,
        sx,
        sub_cy,
        "LIVE",
        sub_font,
        Weight::Bold,
        0,
        traditional_cjk,
        [56, 220, 136],
        None,
    );
    sx += sc(5.0).round() as i32;
    draw_text_centered_y(
        &mut c,
        sx,
        sub_cy,
        "= INSTANT",
        sub_font,
        Weight::SemiBold,
        0,
        traditional_cjk,
        [174, 184, 204],
        None,
    );

    // Right side of sub-header: zero-padded counter `01 / 23` (+ optional page badge).
    let counter_str = format!(
        "{:02} / {:02}",
        view.current_index.max(1),
        view.total_items.max(1)
    );
    let cnt_font = fpx(13.5);
    let (cnt_w, _) = font::measure_proportional(&counter_str, cnt_font, Weight::SemiBold, 0, traditional_cjk);
    let cnt_x = px(1104.0).round() as i32 - cnt_w as i32;
    draw_text_centered_y(
        &mut c,
        cnt_x,
        sub_cy,
        &counter_str,
        cnt_font,
        Weight::SemiBold,
        0,
        traditional_cjk,
        [236, 184, 68],
        None,
    );
    if let Some(badge) = &view.page_badge {
        let bf = fpx(11.5);
        let (bw, _) = font::measure_proportional(badge, bf, Weight::SemiBold, 0, traditional_cjk);
        let bx1 = cnt_x as f32 - sc(12.0);
        let bx0 = bx1 - bw as f32 - sc(16.0);
        c.round_rect(
            bx0,
            sub_cy - sc(10.0),
            bx1,
            sub_cy + sc(10.0),
            sc(4.5),
            [36, 30, 18, 220],
            sc(1.0).max(1.0),
            [176, 132, 52, 200],
        );
        draw_text_centered_y(
            &mut c,
            (bx0 + sc(8.0)).round() as i32,
            sub_cy,
            badge,
            bf,
            Weight::SemiBold,
            0,
            traditional_cjk,
            [240, 194, 82],
            None,
        );
    }

    // Sub-header bottom divider.
    c.fill_rect(
        px(1.0).round() as i32,
        py(SUBBAR_Y1).round() as i32,
        px(PANEL_W - 1.0).round() as i32,
        py(SUBBAR_Y1).round() as i32 + one,
        [48, 56, 74, 175],
    );

    // 4. Left Sidebar (`x = 0..182`, `y = 96..700`).
    let div_x = px(SIDEBAR_W).round() as i32;
    c.fill_rect(
        div_x,
        py(SUBBAR_Y1).round() as i32,
        div_x + one,
        py(BODY_Y1).round() as i32,
        [46, 54, 72, 165],
    );

    let tab_font = fpx(14.0);
    let mut tab_y = 114.0f32;
    for tab in &view.tabs {
        let tab_h = if tab.line2.is_some() { 50.0 } else { 42.0 };
        let cy = py(tab_y + tab_h * 0.5);
        if tab.active {
            c.round_rect_hgrad(
                px(8.0),
                py(tab_y),
                px(SIDEBAR_W - 10.0),
                py(tab_y + tab_h),
                sc(6.5),
                [76, 54, 18, 138],
                [46, 34, 14, 120],
                sc(1.15).max(1.0),
                [212, 156, 56, 240],
            );
        }
        let icon_col = if tab.active {
            [238, 186, 66, 255]
        } else {
            [138, 150, 174, 235]
        };
        draw_icon(&mut c, tab.icon, px(26.0), cy, sc(7.0), s, icon_col);

        let text_col = if tab.active {
            [246, 228, 184]
        } else {
            [184, 195, 214]
        };
        let weight = if tab.active { Weight::SemiBold } else { Weight::Regular };
        let tx = px(44.0).round() as i32;
        let max_tx = px(SIDEBAR_W - 14.0).round() as i32;
        if let Some(line2) = &tab.line2 {
            draw_text_centered_y(&mut c, tx, cy - sc(8.5), &tab.line1, tab_font, weight, 0, traditional_cjk, text_col, Some(max_tx));
            draw_text_centered_y(&mut c, tx, cy + sc(8.5), line2, tab_font, weight, 0, traditional_cjk, text_col, Some(max_tx));
        } else {
            draw_text_centered_y(&mut c, tx, cy, &tab.line1, tab_font, weight, 0, traditional_cjk, text_col, Some(max_tx));
        }
        tab_y += tab_h + 9.0;
    }

    // 5. Right Settings List (`y = 104..696`).
    const SECTION_H: f32 = 29.0;
    const ITEM_H: f32 = 31.2;
    let sec_font = fpx(12.5);
    let label_font = fpx(14.5);
    let val_font = fpx(13.8);
    let live_font = fpx(11.8);

    let mut ry = 104.0f32;
    for (idx, row) in view.rows.iter().enumerate() {
        let rh = match row {
            MenuRow::Section { .. } => SECTION_H,
            MenuRow::Item { .. } => ITEM_H,
        };
        if ry + rh > BODY_Y1 - 4.0 {
            break;
        }
        let rcy = py(ry + rh * 0.5);

        match row {
            MenuRow::Section { icon, title } => {
                draw_icon(&mut c, *icon, px(ROW_ICON_CX), rcy, sc(6.5), s, [230, 172, 54, 255]);
                draw_text_centered_y(
                    &mut c,
                    px(ROW_LABEL_X).round() as i32,
                    rcy,
                    title,
                    sec_font,
                    Weight::Bold,
                    0,
                    traditional_cjk,
                    [232, 176, 62],
                    Some(px(ROW_CARD_X1).round() as i32),
                );
            }
            MenuRow::Item {
                icon,
                label,
                selected,
                control,
            } => {
                // Subtle separator hairline below unselected items (skip if next row is selected or section).
                let next_needs_clean_edge = view.rows.get(idx + 1).is_some_and(|next| {
                    matches!(next, MenuRow::Section { .. } | MenuRow::Item { selected: true, .. })
                });
                if !*selected && !next_needs_clean_edge && idx + 1 < view.rows.len() {
                    let ly = py(ry + rh).round() as i32;
                    c.fill_rect(
                        px(ROW_CARD_X0 + 4.0).round() as i32,
                        ly,
                        px(ROW_CARD_X1 - 4.0).round() as i32,
                        ly + one,
                        [44, 52, 70, 68],
                    );
                }

                // Selected row amber glass highlight card.
                if *selected {
                    c.round_rect_hgrad(
                        px(ROW_CARD_X0),
                        py(ry + 1.0),
                        px(ROW_CARD_X1),
                        py(ry + rh - 1.0),
                        sc(6.0),
                        [86, 61, 18, 134],
                        [56, 41, 15, 118],
                        sc(1.15).max(1.0),
                        [214, 158, 56, 245],
                    );
                }

                let icon_col = if *selected {
                    [246, 198, 78, 255]
                } else {
                    [138, 150, 174, 230]
                };
                draw_icon(&mut c, *icon, px(ROW_ICON_CX), rcy, sc(6.5), s, icon_col);

                let label_col = if *selected {
                    [248, 206, 94]
                } else {
                    [222, 229, 240]
                };
                draw_text_centered_y(
                    &mut c,
                    px(ROW_LABEL_X).round() as i32,
                    rcy,
                    label,
                    label_font,
                    if *selected { Weight::SemiBold } else { Weight::Regular },
                    0,
                    traditional_cjk,
                    label_col,
                    Some(px(CTRL_X0 - 14.0).round() as i32),
                );

                // Right-hand control widget.
                let cx0 = px(CTRL_X0);
                let cx1 = px(CTRL_X1);
                let pill_y0 = rcy - sc(11.0);
                let pill_y1 = rcy + sc(11.0);

                match control {
                    RowControl::Choice {
                        value,
                        live,
                        amber_dot,
                    } => {
                        if *selected {
                            c.round_rect(
                                cx0,
                                pill_y0,
                                cx1,
                                pill_y1,
                                sc(4.5),
                                [17, 21, 31, 220],
                                sc(1.1).max(1.0),
                                [230, 176, 62, 248],
                            );
                            draw_chevron_left(&mut c, cx0 + sc(12.0), rcy, sc(4.2), s, [238, 186, 68, 255]);
                            draw_chevron_right(&mut c, cx1 - sc(12.0), rcy, sc(4.2), s, [238, 186, 68, 255]);

                            let mut right_limit = cx1 - sc(24.0);
                            if *live {
                                let (lw, _) = font::measure_proportional("(Live)", live_font, Weight::Regular, 0, traditional_cjk);
                                let lx = (right_limit - lw as f32).round() as i32;
                                draw_text_centered_y(
                                    &mut c,
                                    lx,
                                    rcy,
                                    "(Live)",
                                    live_font,
                                    Weight::Regular,
                                    0,
                                    traditional_cjk,
                                    [56, 216, 134],
                                    None,
                                );
                                right_limit = lx as f32 - sc(6.0);
                            } else if *amber_dot {
                                c.fill_circle(right_limit - sc(4.0), rcy, sc(2.6), [236, 176, 56, 255]);
                                right_limit -= sc(12.0);
                            }

                            let left_limit = cx0 + sc(24.0);
                            let (vw, _) = font::measure_proportional(value, val_font, Weight::SemiBold, 0, traditional_cjk);
                            let avail_w = (right_limit - left_limit).max(10.0);
                            let center_x = ((cx0 + cx1) * 0.5 - vw as f32 * 0.5)
                                .clamp(left_limit, (right_limit - vw as f32).max(left_limit));
                            let _ = avail_w;
                            draw_text_centered_y(
                                &mut c,
                                center_x.round() as i32,
                                rcy,
                                value,
                                val_font,
                                Weight::SemiBold,
                                0,
                                traditional_cjk,
                                [248, 206, 92],
                                Some(right_limit.round() as i32),
                            );
                        } else {
                            c.round_rect(
                                cx0,
                                pill_y0,
                                cx1,
                                pill_y1,
                                sc(4.5),
                                [14, 18, 28, 218],
                                sc(1.0).max(1.0),
                                [44, 52, 72, 220],
                            );
                            draw_chevron_down(&mut c, cx1 - sc(12.0), rcy, sc(3.8), s, [204, 154, 58, 235]);

                            let mut right_limit = cx1 - sc(24.0);
                            if *live {
                                let (lw, _) = font::measure_proportional("(Live)", live_font, Weight::Regular, 0, traditional_cjk);
                                let lx = (right_limit - lw as f32).round() as i32;
                                draw_text_centered_y(
                                    &mut c,
                                    lx,
                                    rcy,
                                    "(Live)",
                                    live_font,
                                    Weight::Regular,
                                    0,
                                    traditional_cjk,
                                    [54, 214, 132],
                                    None,
                                );
                                right_limit = lx as f32 - sc(8.0);
                            } else if *amber_dot {
                                c.fill_circle(right_limit - sc(3.0), rcy, sc(2.6), [236, 176, 56, 240]);
                                right_limit -= sc(12.0);
                            }

                            draw_text_centered_y(
                                &mut c,
                                (cx0 + sc(12.0)).round() as i32,
                                rcy,
                                value,
                                val_font,
                                Weight::Regular,
                                0,
                                traditional_cjk,
                                [222, 228, 238],
                                Some(right_limit.round() as i32),
                            );
                        }
                    }
                    RowControl::Toggle {
                        on,
                        state_label,
                        live,
                        amber_dot,
                    } => {
                        draw_menu_toggle(&mut c, cx0, rcy, s, *on);
                        let mut tx = (cx0 + sc(44.0)).round() as i32;
                        let st_col = if *on { [62, 224, 138] } else { [170, 180, 198] };
                        let st_w = if *on { Weight::SemiBold } else { Weight::Regular };
                        tx += draw_text_centered_y(
                            &mut c,
                            tx,
                            rcy,
                            state_label,
                            val_font,
                            st_w,
                            0,
                            traditional_cjk,
                            st_col,
                            Some(cx1.round() as i32),
                        );
                        if *live {
                            tx += sc(6.0).round() as i32;
                            draw_text_centered_y(
                                &mut c,
                                tx,
                                rcy,
                                "(Live)",
                                live_font,
                                Weight::Regular,
                                0,
                                traditional_cjk,
                                [54, 214, 132],
                                Some(cx1.round() as i32),
                            );
                        } else if *amber_dot {
                            c.fill_circle(tx as f32 + sc(9.0), rcy, sc(2.6), [236, 176, 56, 240]);
                        }
                    }
                    RowControl::Action { badge, confirming } => {
                        let fill = if *confirming {
                            [96, 58, 14, 228]
                        } else if *selected {
                            [30, 26, 22, 225]
                        } else {
                            [18, 21, 30, 220]
                        };
                        let border = if *selected || *confirming {
                            [232, 178, 62, 250]
                        } else {
                            [142, 108, 46, 220]
                        };
                        c.round_rect(cx0, pill_y0, cx1, pill_y1, sc(4.5), fill, sc(1.05).max(1.0), border);
                        draw_external_open_icon(
                            &mut c,
                            cx1 - sc(13.0),
                            rcy,
                            sc(4.8),
                            s,
                            if *selected || *confirming {
                                [246, 198, 78, 255]
                            } else {
                                [214, 162, 58, 230]
                            },
                        );
                        let (bw, _) = font::measure_proportional(badge, val_font, Weight::SemiBold, 0, traditional_cjk);
                        let text_col = if *confirming {
                            [255, 228, 128]
                        } else {
                            [238, 188, 74]
                        };
                        let bx = ((cx0 + cx1 - sc(16.0)) * 0.5 - bw as f32 * 0.5).max(cx0 + sc(10.0));
                        draw_text_centered_y(
                            &mut c,
                            bx.round() as i32,
                            rcy,
                            badge,
                            val_font,
                            Weight::SemiBold,
                            0,
                            traditional_cjk,
                            text_col,
                            Some((cx1 - sc(26.0)).round() as i32),
                        );
                    }
                }
            }
        }
        ry += rh;
    }

    // 6. Vertical Scrollbar on right edge of settings pane.
    let track_x0 = px(SCROLL_X0);
    let track_x1 = px(SCROLL_X0 + SCROLL_W);
    let track_y0 = py(110.0);
    let track_y1 = py(688.0);
    let track_h = (track_y1 - track_y0).max(1.0);
    c.round_rect(
        track_x0,
        track_y0,
        track_x1,
        track_y1,
        sc(SCROLL_W * 0.5),
        [30, 36, 52, 145],
        0.0,
        [0; 4],
    );
    let total = view.total_rows.max(1) as f32;
    let visible = (view.visible_rows.max(1) as f32).min(total);
    let thumb_h = (track_h * (visible / total)).clamp(sc(38.0), track_h);
    let max_scroll = (view.total_rows.saturating_sub(view.visible_rows)).max(1) as f32;
    let frac = (view.scroll_top as f32 / max_scroll).clamp(0.0, 1.0);
    let thumb_y0 = track_y0 + (track_h - thumb_h) * frac;
    c.round_rect(
        track_x0,
        thumb_y0,
        track_x1,
        thumb_y0 + thumb_h,
        sc(SCROLL_W * 0.5),
        [224, 166, 54, 245],
        0.0,
        [0; 4],
    );

    // 7. Bottom Info / Notice Card (`y = 708..768`).
    let info_fill = if view.info_amber {
        [44, 32, 14, 232]
    } else {
        [15, 19, 30, 232]
    };
    let info_border = if view.info_amber {
        [214, 158, 54, 235]
    } else {
        [48, 57, 78, 220]
    };
    c.round_rect(
        px(12.0),
        py(INFO_Y0),
        px(PANEL_W - 12.0),
        py(INFO_Y1),
        sc(8.0),
        info_fill,
        sc(1.0).max(1.0),
        info_border,
    );
    let info_cy = py((INFO_Y0 + INFO_Y1) * 0.5);
    draw_info_icon(&mut c, px(36.0), info_cy, sc(10.0), s, [234, 178, 60, 255]);

    let info_font = fpx(13.8);
    let info_x0 = px(58.0).round() as i32;
    let info_max_w = (px(PANEL_W - 42.0) - px(58.0)).max(80.0) as u32;
    let info_lines = wrap_proportional(&view.info_text, info_max_w, info_font, Weight::Regular, traditional_cjk, 2);
    let info_col = if view.info_amber {
        [248, 208, 102]
    } else {
        [218, 226, 240]
    };
    let info_clip = Some(px(PANEL_W - 20.0).round() as i32);
    if info_lines.len() == 1 {
        draw_text_centered_y(&mut c, info_x0, info_cy, &info_lines[0], info_font, Weight::Regular, 0, traditional_cjk, info_col, info_clip);
    } else if info_lines.len() >= 2 {
        draw_text_centered_y(&mut c, info_x0, info_cy - sc(9.5), &info_lines[0], info_font, Weight::Regular, 0, traditional_cjk, info_col, info_clip);
        draw_text_centered_y(&mut c, info_x0, info_cy + sc(9.5), &info_lines[1], info_font, Weight::Regular, 0, traditional_cjk, info_col, info_clip);
    }

    // 8. Bottom Keybind Footer Bar (`cy = 797`, centered horizontally).
    draw_footer_bar(&mut c, view, ox, py(FOOTER_CY), PANEL_W * s, s, traditional_cjk);

    Picture {
        width,
        height,
        pixels,
        alpha_blend: true,
    }
}

/// Sleek obsidian-navy translucent glass panel matching the target aesthetic:
/// soft dark outer shadow, deep obsidian fill (`alpha ~236`), subtle warm emblem
/// ambient glow at top-left, and crisp `1px` warm-amber-to-slate border.
fn draw_menu_shell(c: &mut Canvas<'_>, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, s: f32) {
    let (w, h) = (x1 - x0, y1 - y0);
    let (cx, cy, hx, hy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5, w * 0.5, h * 0.5);
    let border_w = (1.15 * s).max(1.0);
    let shadow_r = (9.0 * s).max(4.0);

    let ix0 = (x0 - shadow_r - 1.0).floor().max(0.0) as i32;
    let iy0 = (y0 - shadow_r - 1.0).floor().max(0.0) as i32;
    let ix1 = (x1 + shadow_r + 1.0).ceil().min(c.width as f32) as i32;
    let iy1 = (y1 + shadow_r + 1.0).ceil().min(c.height as f32) as i32;

    let inset = r + border_w + 2.0;
    let (core_x0, core_x1) = ((x0 + inset).ceil() as i32, (x1 - inset).floor() as i32);
    let (core_y0, core_y1) = ((y0 + inset).ceil() as i32, (y1 - inset).floor() as i32);

    let panel_fill = |px: f32, py: f32| -> [u8; 4] {
        let nx = ((px - x0) / w).clamp(0.0, 1.0);
        let ny = ((py - y0) / h).clamp(0.0, 1.0);
        // Subtle warm header ambient lift near top-left Xiaohu emblem, fading cleanly into deep navy.
        let top_band = (1.0 - (ny * 9.0).min(1.0)).powi(2);
        let left_warm = (1.0 - ((nx - 0.08).abs() * 2.4).min(1.0)).powi(2);
        let warm = (top_band * (0.30 + 0.70 * left_warm)).clamp(0.0, 1.0);
        let base_r = 16.0 + warm * 20.0 + (1.0 - ny) * 2.0;
        let base_g = 19.0 + warm * 11.0 + (1.0 - ny) * 2.0;
        let base_b = 30.0 - warm * 2.0 + (1.0 - ny) * 2.0;
        [base_r as u8, base_g as u8, base_b as u8, 238]
    };

    let border_color = |px: f32, py: f32| -> [u8; 4] {
        let nx = ((px - x0) / w).clamp(0.0, 1.0);
        let ny = ((py - y0) / h).clamp(0.0, 1.0);
        // Warm golden-bronze edge along top and upper-right, tapering smoothly to slate-navy at bottom/left.
        let top_shine = (1.0 - (ny * 7.5).min(1.0)).powi(2) * (0.45 + 0.55 * (1.0 - ((nx - 0.14).abs() * 1.6).min(1.0)));
        let right_shine = ((nx - 0.92) / 0.08).clamp(0.0, 1.0) * (1.0 - (ny * 1.15).clamp(0.0, 1.0)).powi(2) * 0.55;
        let warm = (top_shine + right_shine).clamp(0.0, 1.0);
        [
            lerp_u8(54, 212, warm),
            lerp_u8(62, 160, warm),
            lerp_u8(84, 62, warm),
            lerp_u8(200, 240, warm),
        ]
    };

    for y in iy0..iy1 {
        let py = y as f32 + 0.5;
        let ny = ((py - y0) / h).clamp(0.0, 1.0);
        let in_core_y = y >= core_y0 && y < core_y1;
        let row_off = (y * c.width) as usize;
        if in_core_y && ny > 0.14 {
            let lift = (1.0 - ny) * 2.0;
            let flat = [(16.0 + lift) as u8, (19.0 + lift) as u8, (30.0 + lift) as u8, 238];
            let mut x = ix0;
            while x < ix1 {
                if x == core_x0 && core_x0 < core_x1 {
                    c.pixels[row_off + core_x0 as usize..row_off + core_x1 as usize].fill(flat);
                    x = core_x1;
                    continue;
                }
                let px = x as f32 + 0.5;
                let d = sd_round_rect(px, py, cx, cy, hx, hy, r);
                if d <= shadow_r {
                    if d > 0.5 {
                        let t = (1.0 - d / shadow_r).clamp(0.0, 1.0);
                        let a = (t * t * 92.0).round() as u8;
                        if a > 0 {
                            c.blend_px(x, y, [4, 6, 12, a]);
                        }
                    } else {
                        let c_out = (0.5 - d).clamp(0.0, 1.0);
                        let c_in = (0.5 - (d + border_w)).clamp(0.0, 1.0);
                        if c_in > 0.002 {
                            c.blend_cov(x, y, flat, c_in);
                        }
                        let c_bd = (c_out - c_in).max(0.0);
                        if c_bd > 0.002 {
                            c.blend_cov(x, y, border_color(px, py), c_bd);
                        }
                    }
                }
                x += 1;
            }
            continue;
        }
        for x in ix0..ix1 {
            let px = x as f32 + 0.5;
            if in_core_y && x >= core_x0 && x < core_x1 {
                c.pixels[row_off + x as usize] = panel_fill(px, py);
                continue;
            }
            let d = sd_round_rect(px, py, cx, cy, hx, hy, r);
            if d > shadow_r {
                continue;
            }
            if d > 0.5 {
                let t = (1.0 - d / shadow_r).clamp(0.0, 1.0);
                let a = (t * t * 92.0).round() as u8;
                if a > 0 {
                    c.blend_px(x, y, [4, 6, 12, a]);
                }
                continue;
            }
            let c_out = (0.5 - d).clamp(0.0, 1.0);
            let c_in = (0.5 - (d + border_w)).clamp(0.0, 1.0);
            let fill = panel_fill(px, py);
            if c_in > 0.002 {
                c.blend_cov(x, y, fill, c_in);
            }
            let c_bd = (c_out - c_in).max(0.0);
            if c_bd > 0.002 {
                c.blend_cov(x, y, border_color(px, py), c_bd);
            }
        }
    }
}

/// Glowing emerald (ON) or recessed slate (OFF) toggle switch tuned to match the mockup.
fn draw_menu_toggle(c: &mut Canvas<'_>, x0: f32, cy: f32, s: f32, on: bool) {
    let w = 36.0 * s;
    let h = 18.0 * s;
    let r = h * 0.5;
    let y0 = cy - r;
    let y1 = cy + r;
    let x1 = x0 + w;

    if on {
        c.round_rect(
            x0 - 2.5 * s,
            y0 - 2.5 * s,
            x1 + 2.5 * s,
            y1 + 2.5 * s,
            r + 2.5 * s,
            [36, 224, 118, 48],
            0.0,
            [0; 4],
        );
        c.round_rect_hgrad(
            x0,
            y0,
            x1,
            y1,
            r,
            [26, 184, 96, 255],
            [62, 232, 136, 255],
            (1.0 * s).max(1.0),
            [116, 248, 174, 215],
        );
        let knob_x = x1 - r;
        c.fill_circle(knob_x, cy + 0.6 * s, r - 2.2 * s, [12, 54, 28, 110]);
        c.fill_circle(knob_x, cy, r - 2.4 * s, [252, 254, 255, 255]);
    } else {
        c.round_rect(
            x0,
            y0,
            x1,
            y1,
            r,
            [42, 50, 68, 240],
            (1.0 * s).max(1.0),
            [70, 82, 106, 215],
        );
        let knob_x = x0 + r;
        c.fill_circle(knob_x, cy + 0.5 * s, r - 2.2 * s, [10, 13, 20, 115]);
        c.fill_circle(knob_x, cy, r - 2.5 * s, [224, 232, 244, 255]);
    }
}

/// Tiny decorative inline switch beside `CHANGES AUTO-SAVE`.
fn draw_mini_switch(c: &mut Canvas<'_>, x0: f32, cy: f32, s: f32) {
    let w = 22.0 * s;
    let h = 11.5 * s;
    let r = h * 0.5;
    c.round_rect(
        x0,
        cy - r,
        x0 + w,
        cy + r,
        r,
        [38, 46, 64, 235],
        (0.9 * s).max(1.0),
        [78, 90, 114, 210],
    );
    c.fill_circle(x0 + w - r, cy, r - 1.9 * s, [238, 244, 252, 255]);
}

/// Centered bottom keybind footer bar matching the mockup's 4 clean items.
#[allow(clippy::too_many_arguments)]
fn draw_footer_bar(
    c: &mut Canvas<'_>,
    view: &MenuView,
    panel_x0: f32,
    cy: f32,
    panel_w: f32,
    s: f32,
    traditional_cjk: bool,
) {
    let f_key = (12.0 * s).round().max(8.0) as u32;
    let f_cap = (11.5 * s).round().max(8.0) as u32;
    let gap_sm = 6.0 * s;
    let gap_item = 30.0 * s;
    let icon_w = 13.0 * s;
    let cap_pad = 7.5 * s;

    let (m_k_w, _) = font::measure_proportional(&view.footer_move.0, f_key, Weight::SemiBold, 0, traditional_cjk);
    let (m_l_w, _) = font::measure_proportional(&view.footer_move.1, f_key, Weight::Regular, 0, traditional_cjk);
    let w1 = icon_w + gap_sm + m_k_w as f32 + gap_sm + m_l_w as f32;

    let (c_k_w, _) = font::measure_proportional(&view.footer_change.0, f_key, Weight::SemiBold, 0, traditional_cjk);
    let (c_l_w, _) = font::measure_proportional(&view.footer_change.1, f_key, Weight::Regular, 0, traditional_cjk);
    let w2 = icon_w + gap_sm + c_k_w as f32 + gap_sm + c_l_w as f32;

    let (a_cap_w, _) = font::measure_proportional(&view.footer_apply.0, f_cap, Weight::Regular, 0, traditional_cjk);
    let (a_k_w, _) = font::measure_proportional(&view.footer_apply.1, f_key, Weight::SemiBold, 0, traditional_cjk);
    let (a_l_w, _) = font::measure_proportional(&view.footer_apply.2, f_key, Weight::Regular, 0, traditional_cjk);
    let cap1_w = a_cap_w as f32 + cap_pad * 2.0;
    let w3 = cap1_w + gap_sm + a_k_w as f32 + gap_sm + a_l_w as f32;

    let (f_cap_w, _) = font::measure_proportional(&view.footer_close.0, f_cap, Weight::Regular, 0, traditional_cjk);
    let (f_l_w, _) = font::measure_proportional(&view.footer_close.1, f_key, Weight::Regular, 0, traditional_cjk);
    let cap2_w = (f_cap_w as f32 + cap_pad * 2.0).max(24.0 * s);
    let w4 = cap2_w + gap_sm + f_l_w as f32;

    let total_w = w1 + w2 + w3 + w4 + gap_item * 3.0;
    let mut x = panel_x0 + (panel_w - total_w) * 0.5;

    // 1. ↕ UP/DOWN MOVE
    draw_double_arrow_v(c, x + icon_w * 0.5, cy, 5.5 * s, s, [218, 226, 240, 240]);
    x += icon_w + gap_sm;
    draw_text_centered_y(c, x.round() as i32, cy, &view.footer_move.0, f_key, Weight::SemiBold, 0, traditional_cjk, [230, 236, 246], None);
    x += m_k_w as f32 + gap_sm;
    draw_text_centered_y(c, x.round() as i32, cy, &view.footer_move.1, f_key, Weight::Regular, 0, traditional_cjk, [144, 156, 178], None);
    x += m_l_w as f32 + gap_item;

    // 2. ↔ L/R CHANGE
    draw_double_arrow_h(c, x + icon_w * 0.5, cy, 5.5 * s, s, [218, 226, 240, 240]);
    x += icon_w + gap_sm;
    draw_text_centered_y(c, x.round() as i32, cy, &view.footer_change.0, f_key, Weight::SemiBold, 0, traditional_cjk, [230, 236, 246], None);
    x += c_k_w as f32 + gap_sm;
    draw_text_centered_y(c, x.round() as i32, cy, &view.footer_change.1, f_key, Weight::Regular, 0, traditional_cjk, [144, 156, 178], None);
    x += c_l_w as f32 + gap_item;

    // 3. [Enter] ENTER APPLY
    c.round_rect(
        x,
        cy - 10.0 * s,
        x + cap1_w,
        cy + 10.0 * s,
        4.0 * s,
        [26, 32, 48, 232],
        (1.0 * s).max(1.0),
        [62, 72, 96, 225],
    );
    draw_text_centered_y(
        c,
        (x + (cap1_w - a_cap_w as f32) * 0.5).round() as i32,
        cy,
        &view.footer_apply.0,
        f_cap,
        Weight::Regular,
        0,
        traditional_cjk,
        [218, 226, 240],
        None,
    );
    x += cap1_w + gap_sm;
    draw_text_centered_y(c, x.round() as i32, cy, &view.footer_apply.1, f_key, Weight::SemiBold, 0, traditional_cjk, [236, 184, 68], None);
    x += a_k_w as f32 + gap_sm;
    draw_text_centered_y(c, x.round() as i32, cy, &view.footer_apply.2, f_key, Weight::Regular, 0, traditional_cjk, [144, 156, 178], None);
    x += a_l_w as f32 + gap_item;

    // 4. [F1] CLOSE
    c.round_rect(
        x,
        cy - 10.0 * s,
        x + cap2_w,
        cy + 10.0 * s,
        4.0 * s,
        [26, 32, 48, 232],
        (1.0 * s).max(1.0),
        [62, 72, 96, 225],
    );
    draw_text_centered_y(
        c,
        (x + (cap2_w - f_cap_w as f32) * 0.5).round() as i32,
        cy,
        &view.footer_close.0,
        f_cap,
        Weight::Regular,
        0,
        traditional_cjk,
        [218, 226, 240],
        None,
    );
    x += cap2_w + gap_sm;
    draw_text_centered_y(c, x.round() as i32, cy, &view.footer_close.1, f_key, Weight::Regular, 0, traditional_cjk, [144, 156, 178], None);
}

// ---------------------------------------------------------------------------
// Proportional Text Drawing & Word Wrapping
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_text_centered_y(
    c: &mut Canvas<'_>,
    x: i32,
    cy: f32,
    text: &str,
    px_height: u32,
    weight: Weight,
    extra_px: i32,
    traditional_cjk: bool,
    rgb: [u8; 3],
    max_x: Option<i32>,
) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let Some(run) = font::rasterize_proportional(text, px_height, weight, extra_px, traditional_cjk) else {
        return 0;
    };
    // If clipped against `max_x`, cleanly elide with `...` so strings never bleed into controls.
    if let Some(mx) = max_x
        && x + run.advance as i32 > mx
    {
        let avail = (mx - x).max(0) as u32;
        let elided = elide_text(text, avail, px_height, weight, extra_px, traditional_cjk);
        if let Some(elided_run) = font::rasterize_proportional(&elided, px_height, weight, extra_px, traditional_cjk) {
            blit_text_run(c, x, cy, &elided_run, rgb, max_x);
            return elided_run.advance as i32;
        }
    }
    blit_text_run(c, x, cy, &run, rgb, max_x);
    run.advance as i32
}

fn blit_text_run(c: &mut Canvas<'_>, x: i32, cy: f32, run: &TextRun, rgb: [u8; 3], max_x: Option<i32>) {
    // True optical cap-height centering using GDI `tmAscent` and `px_height`:
    // keeps uppercase & mixed-case text dead-center inside pills, keycaps, and rows.
    let cap_mid = (run.ascent as f32 - run.px_height as f32 * 0.35).clamp(0.0, run.height as f32);
    let y0 = (cy - cap_mid).round() as i32;
    let draw_x0 = x - run.pad_x as i32;
    let clip_r = max_x.map_or(c.width, |m| m.min(c.width));
    for ry in 0..run.height as i32 {
        let py = y0 + ry;
        if py < 0 || py >= c.height {
            continue;
        }
        let row_idx = ry as usize * run.width as usize;
        for rx in 0..run.width as i32 {
            let px = draw_x0 + rx;
            if px < 0 || px >= clip_r {
                continue;
            }
            let a = run.alpha[row_idx + rx as usize];
            if a > 0 {
                c.blend_px(px, py, [rgb[0], rgb[1], rgb[2], a]);
            }
        }
    }
}

fn elide_text(
    text: &str,
    max_w: u32,
    px_height: u32,
    weight: Weight,
    extra_px: i32,
    traditional_cjk: bool,
) -> String {
    let (ell_w, _) = font::measure_proportional("...", px_height, weight, extra_px, traditional_cjk);
    if max_w <= ell_w {
        return String::new();
    }
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        let (w, _) = font::measure_proportional(&out, px_height, weight, extra_px, traditional_cjk);
        if w + ell_w > max_w {
            out.pop();
            break;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.push_str("...");
    out
}

fn wrap_proportional(
    text: &str,
    max_w: u32,
    px_height: u32,
    weight: Weight,
    traditional_cjk: bool,
    max_lines: usize,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let candidate = if cur.is_empty() {
            word.to_owned()
        } else {
            format!("{cur} {word}")
        };
        let (w, _) = font::measure_proportional(&candidate, px_height, weight, 0, traditional_cjk);
        if w <= max_w || cur.is_empty() {
            cur = candidate;
        } else {
            lines.push(cur);
            cur = word.to_owned();
            if lines.len() + 1 >= max_lines {
                // Append the rest onto the final line and elide cleanly if needed.
                break;
            }
        }
    }
    // Collect any remaining words after early break onto the final line.
    if !cur.is_empty() {
        let already: usize = lines
            .iter()
            .map(|l| l.split_whitespace().count())
            .sum::<usize>()
            + cur.split_whitespace().count();
        for rest in text.split_whitespace().skip(already) {
            cur.push(' ');
            cur.push_str(rest);
        }
        let (w, _) = font::measure_proportional(&cur, px_height, weight, 0, traditional_cjk);
        if w > max_w {
            cur = elide_text(&cur, max_w, px_height, weight, 0, traditional_cjk);
        }
        lines.push(cur);
    }
    if lines.is_empty() && !text.is_empty() {
        lines.push(elide_text(text, max_w, px_height, weight, 0, traditional_cjk));
    }
    lines
}

// ---------------------------------------------------------------------------
// Subpixel-Antialiased SDF Vector Drawing Primitives & Icon Library
// ---------------------------------------------------------------------------

#[inline]
fn sd_segment(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let pax = px - a.0;
    let pay = py - a.1;
    let bax = b.0 - a.0;
    let bay = b.1 - a.1;
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay).max(1e-6)).clamp(0.0, 1.0);
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

fn stroke_line(c: &mut Canvas<'_>, a: (f32, f32), b: (f32, f32), thickness: f32, col: [u8; 4]) {
    let hr = thickness * 0.5;
    let pad = hr + 1.5;
    let ix0 = (a.0.min(b.0) - pad).floor().max(0.0) as i32;
    let iy0 = (a.1.min(b.1) - pad).floor().max(0.0) as i32;
    let ix1 = (a.0.max(b.0) + pad).ceil().min(c.width as f32) as i32;
    let iy1 = (a.1.max(b.1) + pad).ceil().min(c.height as f32) as i32;
    for y in iy0..iy1 {
        let py = y as f32 + 0.5;
        for x in ix0..ix1 {
            let px = x as f32 + 0.5;
            let d = sd_segment(px, py, a, b) - hr;
            if d < 0.5 {
                c.blend_cov(x, y, col, 0.5 - d);
            }
        }
    }
}

fn stroke_polyline(c: &mut Canvas<'_>, pts: &[(f32, f32)], closed: bool, thickness: f32, col: [u8; 4]) {
    if pts.len() < 2 {
        return;
    }
    let hr = thickness * 0.5;
    let pad = hr + 1.5;
    let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
    let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
    for &(px, py) in pts {
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    let ix0 = (min_x - pad).floor().max(0.0) as i32;
    let iy0 = (min_y - pad).floor().max(0.0) as i32;
    let ix1 = (max_x + pad).ceil().min(c.width as f32) as i32;
    let iy1 = (max_y + pad).ceil().min(c.height as f32) as i32;
    let seg_count = if closed { pts.len() } else { pts.len() - 1 };

    // Union SDF across all segments avoids double-blending alpha at shared vertices!
    for y in iy0..iy1 {
        let py = y as f32 + 0.5;
        for x in ix0..ix1 {
            let px = x as f32 + 0.5;
            let mut d = f32::MAX;
            for i in 0..seg_count {
                let a = pts[i];
                let b = pts[(i + 1) % pts.len()];
                d = d.min(sd_segment(px, py, a, b));
            }
            let edge = d - hr;
            if edge < 0.5 {
                c.blend_cov(x, y, col, 0.5 - edge);
            }
        }
    }
}

fn stroke_circle(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, thickness: f32, col: [u8; 4]) {
    let hr = thickness * 0.5;
    let pad = r + hr + 1.5;
    let ix0 = (cx - pad).floor().max(0.0) as i32;
    let iy0 = (cy - pad).floor().max(0.0) as i32;
    let ix1 = (cx + pad).ceil().min(c.width as f32) as i32;
    let iy1 = (cy + pad).ceil().min(c.height as f32) as i32;
    for y in iy0..iy1 {
        let dy = (y as f32 + 0.5) - cy;
        for x in ix0..ix1 {
            let dx = (x as f32 + 0.5) - cx;
            let d = ((dx * dx + dy * dy).sqrt() - r).abs() - hr;
            if d < 0.5 {
                c.blend_cov(x, y, col, 0.5 - d);
            }
        }
    }
}

fn stroke_arc(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, a0_deg: f32, a1_deg: f32, thickness: f32, col: [u8; 4]) {
    let steps = 16usize;
    let mut pts = Vec::with_capacity(steps + 1);
    let r0 = a0_deg.to_radians();
    let r1 = a1_deg.to_radians();
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let a = r0 + (r1 - r0) * t;
        pts.push((cx + a.cos() * r, cy + a.sin() * r));
    }
    stroke_polyline(c, &pts, false, thickness, col);
}

fn stroke_round_rect(
    c: &mut Canvas<'_>,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    thickness: f32,
    col: [u8; 4],
) {
    c.round_rect(x0, y0, x1, y1, radius, [0; 4], thickness, col);
}

fn draw_chevron_left(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, s: f32, col: [u8; 4]) {
    let pts = [
        (cx + r * 0.45, cy - r * 0.92),
        (cx - r * 0.55, cy),
        (cx + r * 0.45, cy + r * 0.92),
    ];
    stroke_polyline(c, &pts, false, (1.45 * s).max(1.1), col);
}

fn draw_chevron_right(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, s: f32, col: [u8; 4]) {
    let pts = [
        (cx - r * 0.45, cy - r * 0.92),
        (cx + r * 0.55, cy),
        (cx - r * 0.45, cy + r * 0.92),
    ];
    stroke_polyline(c, &pts, false, (1.45 * s).max(1.1), col);
}

fn draw_chevron_down(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, s: f32, col: [u8; 4]) {
    let pts = [
        (cx - r * 0.95, cy - r * 0.40),
        (cx, cy + r * 0.55),
        (cx + r * 0.95, cy - r * 0.40),
    ];
    stroke_polyline(c, &pts, false, (1.40 * s).max(1.1), col);
}

fn draw_external_open_icon(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, s: f32, col: [u8; 4]) {
    let t = (1.25 * s).max(1.0);
    // Open square (top-left, bottom-left, bottom-right, mid-right).
    let box_pts = [
        (cx - r * 0.05, cy - r * 0.85),
        (cx - r * 0.85, cy - r * 0.85),
        (cx - r * 0.85, cy + r * 0.85),
        (cx + r * 0.85, cy + r * 0.85),
        (cx + r * 0.85, cy + r * 0.05),
    ];
    stroke_polyline(c, &box_pts, false, t, col);
    // Diagonal arrow pointing top-right + head.
    stroke_line(c, (cx - r * 0.15, cy + r * 0.15), (cx + r * 0.85, cy - r * 0.85), t, col);
    let head = [
        (cx + r * 0.25, cy - r * 0.85),
        (cx + r * 0.85, cy - r * 0.85),
        (cx + r * 0.85, cy - r * 0.25),
    ];
    stroke_polyline(c, &head, false, t, col);
}

fn draw_info_icon(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, s: f32, col: [u8; 4]) {
    let t = (1.65 * s).max(1.2);
    stroke_circle(c, cx, cy, r, t, col);
    c.fill_circle(cx, cy - r * 0.36, (1.25 * s).max(1.0), col);
    stroke_line(c, (cx, cy - r * 0.04), (cx, cy + r * 0.46), (1.75 * s).max(1.2), col);
}

fn draw_double_arrow_v(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, s: f32, col: [u8; 4]) {
    let t = (1.3 * s).max(1.0);
    stroke_line(c, (cx, cy - r), (cx, cy + r), t, col);
    stroke_polyline(c, &[(cx - r * 0.55, cy - r * 0.42), (cx, cy - r), (cx + r * 0.55, cy - r * 0.42)], false, t, col);
    stroke_polyline(c, &[(cx - r * 0.55, cy + r * 0.42), (cx, cy + r), (cx + r * 0.55, cy + r * 0.42)], false, t, col);
}

fn draw_double_arrow_h(c: &mut Canvas<'_>, cx: f32, cy: f32, r: f32, s: f32, col: [u8; 4]) {
    let t = (1.3 * s).max(1.0);
    stroke_line(c, (cx - r, cy), (cx + r, cy), t, col);
    stroke_polyline(c, &[(cx - r * 0.42, cy - r * 0.55), (cx - r, cy), (cx - r * 0.42, cy + r * 0.55)], false, t, col);
    stroke_polyline(c, &[(cx + r * 0.42, cy - r * 0.55), (cx + r, cy), (cx + r * 0.42, cy + r * 0.55)], false, t, col);
}

/// Draws a crisp SDF vector icon centered at `(cx, cy)` with half-size `r`.
fn draw_icon(c: &mut Canvas<'_>, icon: MenuIcon, cx: f32, cy: f32, r: f32, s: f32, col: [u8; 4]) {
    let t = (1.35 * s).max(1.05);
    let p = |nx: f32, ny: f32| (cx + nx * r, cy + ny * r);

    match icon {
        MenuIcon::Monitor => {
            stroke_round_rect(c, cx - 0.85 * r, cy - 0.72 * r, cx + 0.85 * r, cy + 0.36 * r, 0.22 * r, t, col);
            stroke_line(c, p(0.0, 0.36), p(0.0, 0.76), t, col);
            stroke_line(c, p(-0.44, 0.76), p(0.44, 0.76), t, col);
        }
        MenuIcon::Eye => {
            let mut top = Vec::with_capacity(9);
            let mut bot = Vec::with_capacity(9);
            for i in 0..=8 {
                let u = -1.0 + 2.0 * (i as f32 / 8.0);
                let y = (1.0 - u * u).max(0.0).powf(0.75) * 0.54;
                top.push(p(u * 0.88, -y));
                bot.push(p(u * 0.88, y));
            }
            stroke_polyline(c, &top, false, t, col);
            stroke_polyline(c, &bot, false, t, col);
            stroke_circle(c, cx, cy, 0.28 * r, t, col);
        }
        MenuIcon::Cube => {
            let hex = [
                p(0.0, -0.86),
                p(0.76, -0.43),
                p(0.76, 0.43),
                p(0.0, 0.86),
                p(-0.76, 0.43),
                p(-0.76, -0.43),
            ];
            stroke_polyline(c, &hex, true, t, col);
            stroke_line(c, p(0.0, 0.0), p(-0.72, -0.41), t * 0.9, col);
            stroke_line(c, p(0.0, 0.0), p(0.72, -0.41), t * 0.9, col);
            stroke_line(c, p(0.0, 0.0), p(0.0, 0.82), t * 0.9, col);
        }
        MenuIcon::Spark => {
            let star = [
                p(0.0, -0.86),
                p(0.24, -0.24),
                p(0.86, 0.0),
                p(0.24, 0.24),
                p(0.0, 0.86),
                p(-0.24, 0.24),
                p(-0.86, 0.0),
                p(-0.24, -0.24),
            ];
            stroke_polyline(c, &star, true, t * 0.95, col);
        }
        MenuIcon::Sun => {
            stroke_circle(c, cx, cy, 0.34 * r, t, col);
            for k in 0..8 {
                let a = (k as f32 * 45.0).to_radians();
                let (ca, sa) = (a.cos(), a.sin());
                stroke_line(c, p(ca * 0.56, sa * 0.56), p(ca * 0.88, sa * 0.88), t * 0.95, col);
            }
        }
        MenuIcon::Layers => {
            let top = [p(0.0, -0.78), p(0.82, -0.32), p(0.0, 0.12), p(-0.82, -0.32)];
            stroke_polyline(c, &top, true, t * 0.95, col);
            stroke_polyline(c, &[p(-0.78, 0.06), p(0.0, 0.48), p(0.78, 0.06)], false, t * 0.95, col);
            stroke_polyline(c, &[p(-0.78, 0.40), p(0.0, 0.82), p(0.78, 0.40)], false, t * 0.95, col);
        }
        MenuIcon::Bolt => {
            let pts = [
                p(0.14, -0.88),
                p(-0.56, 0.06),
                p(0.04, 0.06),
                p(-0.14, 0.88),
                p(0.56, -0.06),
                p(-0.04, -0.06),
            ];
            stroke_polyline(c, &pts, true, t * 0.95, col);
        }
        MenuIcon::StarGear => {
            stroke_circle(c, cx, cy, 0.44 * r, t, col);
            c.fill_circle(cx, cy, 0.15 * r, col);
            for k in 0..8 {
                let a = (k as f32 * 45.0).to_radians();
                let (ca, sa) = (a.cos(), a.sin());
                stroke_line(c, p(ca * 0.48, sa * 0.48), p(ca * 0.82, sa * 0.82), t, col);
            }
        }
        MenuIcon::Gauge => {
            stroke_arc(c, cx, cy + 0.14 * r, 0.76 * r, 165.0, 375.0, t, col);
            c.fill_circle(cx, cy + 0.22 * r, 0.16 * r, col);
            stroke_line(c, p(0.0, 0.22), p(0.46, -0.28), t, col);
        }
        MenuIcon::Wave => {
            let mut pts = Vec::with_capacity(13);
            for i in 0..=12 {
                let u = i as f32 / 12.0;
                let x = -0.86 + 1.72 * u;
                let y = -(u * std::f32::consts::TAU).sin() * 0.60;
                pts.push(p(x, y));
            }
            stroke_polyline(c, &pts, false, t, col);
        }
        MenuIcon::Fullscreen => {
            let b = 0.72;
            let l = 0.36;
            stroke_polyline(c, &[p(-b, -b + l), p(-b, -b), p(-b + l, -b)], false, t, col);
            stroke_polyline(c, &[p(b - l, -b), p(b, -b), p(b, -b + l)], false, t, col);
            stroke_polyline(c, &[p(-b, b - l), p(-b, b), p(-b + l, b)], false, t, col);
            stroke_polyline(c, &[p(b - l, b), p(b, b), p(b, b - l)], false, t, col);
        }
        MenuIcon::FpsBadge => {
            stroke_round_rect(c, cx - 0.88 * r, cy - 0.56 * r, cx + 0.88 * r, cy + 0.56 * r, 0.28 * r, t, col);
            c.fill_circle(cx - 0.34 * r, cy, 0.17 * r, col);
            stroke_line(c, p(0.06, -0.18), p(0.48, -0.18), t * 0.9, col);
            stroke_line(c, p(0.06, 0.18), p(0.36, 0.18), t * 0.9, col);
        }
        MenuIcon::Bars => {
            let bw = 0.26 * r;
            c.round_rect(cx - 0.72 * r, cy + 0.10 * r, cx - 0.72 * r + bw, cy + 0.74 * r, 0.08 * r, col, 0.0, [0; 4]);
            c.round_rect(cx - 0.13 * r, cy - 0.24 * r, cx - 0.13 * r + bw, cy + 0.74 * r, 0.08 * r, col, 0.0, [0; 4]);
            c.round_rect(cx + 0.46 * r, cy - 0.66 * r, cx + 0.46 * r + bw, cy + 0.74 * r, 0.08 * r, col, 0.0, [0; 4]);
        }
        MenuIcon::Globe => {
            stroke_circle(c, cx, cy, 0.74 * r, t, col);
            stroke_line(c, p(-0.72, 0.0), p(0.72, 0.0), t * 0.85, col);
            stroke_line(c, p(0.0, -0.72), p(0.0, 0.72), t * 0.85, col);
        }
        MenuIcon::Mouse => {
            stroke_round_rect(c, cx - 0.52 * r, cy - 0.82 * r, cx + 0.52 * r, cy + 0.82 * r, 0.50 * r, t, col);
            stroke_line(c, p(0.0, -0.48), p(0.0, -0.12), t, col);
        }
        MenuIcon::Keyboard => {
            stroke_round_rect(c, cx - 0.88 * r, cy - 0.54 * r, cx + 0.88 * r, cy + 0.54 * r, 0.22 * r, t, col);
            for kx in [-0.46, 0.0, 0.46] {
                c.fill_circle(cx + kx * r, cy - 0.14 * r, (0.95 * s).max(0.85), col);
            }
            stroke_line(c, p(-0.42, 0.22), p(0.42, 0.22), t * 0.9, col);
        }
        MenuIcon::Gamepad => {
            stroke_round_rect(c, cx - 0.88 * r, cy - 0.48 * r, cx + 0.88 * r, cy + 0.48 * r, 0.46 * r, t, col);
            stroke_line(c, p(-0.50, 0.0), p(-0.20, 0.0), t * 0.9, col);
            stroke_line(c, p(-0.35, -0.16), p(-0.35, 0.16), t * 0.9, col);
            c.fill_circle(cx + 0.28 * r, cy - 0.10 * r, (1.05 * s).max(0.9), col);
            c.fill_circle(cx + 0.50 * r, cy + 0.10 * r, (1.05 * s).max(0.9), col);
        }
        MenuIcon::KeyList => {
            stroke_round_rect(c, cx - 0.80 * r, cy - 0.64 * r, cx + 0.80 * r, cy + 0.64 * r, 0.20 * r, t, col);
            stroke_line(c, p(-0.44, -0.24), p(0.44, -0.24), t * 0.85, col);
            stroke_line(c, p(-0.44, 0.02), p(0.44, 0.02), t * 0.85, col);
            stroke_line(c, p(-0.44, 0.28), p(0.22, 0.28), t * 0.85, col);
        }
        MenuIcon::Restart => {
            stroke_arc(c, cx, cy, 0.66 * r, -30.0, 260.0, t, col);
            stroke_polyline(c, &[p(0.32, -0.78), p(0.66, -0.44), p(0.24, -0.34)], false, t, col);
        }
        MenuIcon::Power => {
            stroke_arc(c, cx, cy + 0.06 * r, 0.66 * r, -55.0, 235.0, t, col);
            stroke_line(c, p(0.0, -0.82), p(0.0, -0.06), t, col);
        }
        MenuIcon::Reset => {
            stroke_arc(c, cx, cy, 0.66 * r, -80.0, 210.0, t, col);
            stroke_polyline(c, &[p(-0.32, -0.78), p(-0.66, -0.44), p(-0.24, -0.34)], false, t, col);
        }
        MenuIcon::Export => {
            stroke_polyline(c, &[p(-0.74, 0.14), p(-0.74, 0.72), p(0.74, 0.72), p(0.74, 0.14)], false, t, col);
            stroke_line(c, p(0.0, 0.34), p(0.0, -0.74), t, col);
            stroke_polyline(c, &[p(-0.38, -0.38), p(0.0, -0.76), p(0.38, -0.38)], false, t, col);
        }
        MenuIcon::Import => {
            stroke_polyline(c, &[p(-0.74, 0.14), p(-0.74, 0.72), p(0.74, 0.72), p(0.74, 0.14)], false, t, col);
            stroke_line(c, p(0.0, -0.74), p(0.0, 0.34), t, col);
            stroke_polyline(c, &[p(-0.38, -0.02), p(0.0, 0.36), p(0.38, -0.02)], false, t, col);
        }
        MenuIcon::Close => {
            stroke_line(c, p(-0.58, -0.58), p(0.58, 0.58), t, col);
            stroke_line(c, p(-0.58, 0.58), p(0.58, -0.58), t, col);
        }
    }
}

/// Public preview helper for tests: rasterises `view` for a `(back_w, back_h)`
/// output size and returns straight RGBA pixels `(width, height, rgba_bytes)`.
pub fn render_menu_rgba(view: &MenuView, back_w: u32, back_h: u32) -> (u32, u32, Vec<u8>) {
    let pic = raster_menu(view, back_w, back_h);
    let mut bytes = Vec::with_capacity(pic.pixels.len() * 4);
    for p in pic.pixels {
        bytes.extend_from_slice(&p);
    }
    (pic.width, pic.height, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_raster_produces_non_empty_alpha_blended_picture_at_all_resolutions() {
        let view = MenuView {
            brand: "XIAOHU".to_owned(),
            title: "SETTINGS".to_owned(),
            close_keys: "F1 / ESC / B".to_owned(),
            close_label: "CLOSE".to_owned(),
            page_badge: None,
            current_index: 1,
            total_items: 26,
            tabs: vec![
                SidebarTab {
                    icon: MenuIcon::Monitor,
                    line1: "Visual /".to_owned(),
                    line2: Some("Upscaling".to_owned()),
                    active: true,
                },
                SidebarTab {
                    icon: MenuIcon::Gauge,
                    line1: "Frame Gen /".to_owned(),
                    line2: Some("Performance".to_owned()),
                    active: false,
                },
            ],
            rows: vec![
                MenuRow::Section {
                    icon: MenuIcon::Monitor,
                    title: "VISUAL / UPSCALING".to_owned(),
                },
                MenuRow::Item {
                    icon: MenuIcon::Eye,
                    label: "Upscaler mode".to_owned(),
                    selected: true,
                    control: RowControl::Choice {
                        value: "Balanced".to_owned(),
                        live: true,
                        amber_dot: false,
                    },
                },
                MenuRow::Item {
                    icon: MenuIcon::Sun,
                    label: "Ray Tracing (HW DXR)".to_owned(),
                    selected: false,
                    control: RowControl::Toggle {
                        on: true,
                        state_label: "On".to_owned(),
                        live: false,
                        amber_dot: false,
                    },
                },
            ],
            scroll_top: 0,
            visible_rows: 19,
            total_rows: 31,
            info_text: "Changes auto-save to victory-settings.txt and settings.ini.".to_owned(),
            info_amber: false,
            footer_move: ("UP/DOWN".to_owned(), "MOVE".to_owned()),
            footer_change: ("L/R".to_owned(), "CHANGE".to_owned()),
            footer_apply: ("Enter".to_owned(), "ENTER".to_owned(), "APPLY".to_owned()),
            footer_close: ("F1".to_owned(), "CLOSE".to_owned()),
        };

        for (w, h) in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)] {
            let pic = raster_menu(&view, w, h);
            assert!(pic.alpha_blend);
            assert!(pic.width <= w && pic.height <= h, "menu {}x{} overflows {}x{}", pic.width, pic.height, w, h);
            // Outer corners stay transparent while center is opaque-ish obsidian glass.
            assert_eq!(pic.pixels[0][3], 0);
            let center = pic.pixels[(pic.height as usize / 2) * pic.width as usize + (pic.width as usize / 2)];
            assert!(center[3] > 200);
        }
    }
}
