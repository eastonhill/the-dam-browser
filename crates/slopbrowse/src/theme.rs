//! Semantic colour themes and layout metrics for the browser chrome and built-in pages.

use crate::settings::{Density, ThemeMode};
use slop_gfx::{Color, rgb};

/// Format a `0x00RRGGBB` colour as `#rrggbb` for HTML/CSS pages.
pub fn hex(c: Color) -> String {
    format!("#{:06x}", c & 0x00ff_ffff)
}

/// Vertical and sidebar dimensions of the chrome in CSS pixels for a chosen [`Density`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub tab_height: f32,
    pub bar_height: f32,
    pub total_height: f32,
    pub field_pad_y: f32,
    pub field_radius: f32,
    pub tab_radius: f32,
    pub button_w: f32,
    pub sidebar_expanded_w: f32,
    pub sidebar_collapsed_w: f32,
    pub sidebar_row_h: f32,
}

impl Metrics {
    pub const fn for_density(density: Density) -> Metrics {
        match density {
            Density::Normal => Metrics {
                tab_height: 30.0,
                bar_height: 44.0,
                total_height: 74.0,
                field_pad_y: 6.0,
                field_radius: 9.0,
                tab_radius: 7.0,
                button_w: 32.0,
                sidebar_expanded_w: 228.0,
                sidebar_collapsed_w: 50.0,
                sidebar_row_h: 34.0,
            },
            Density::Compact => Metrics {
                tab_height: 26.0,
                bar_height: 38.0,
                total_height: 64.0,
                field_pad_y: 4.0,
                field_radius: 7.0,
                tab_radius: 6.0,
                button_w: 28.0,
                sidebar_expanded_w: 208.0,
                sidebar_collapsed_w: 46.0,
                sidebar_row_h: 30.0,
            },
        }
    }
}

/// A complete colour palette for the browser chrome and internal pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub mode: ThemeMode,
    pub is_dark: bool,
    // Tab strip
    pub strip_bg: Color,
    pub tab_active_bg: Color,
    pub tab_hover_bg: Color,
    pub tab_sep: Color,
    pub tab_drag_ring: Color,
    // Toolbar
    pub toolbar_bg: Color,
    pub toolbar_line: Color,
    pub btn_hover: Color,
    pub btn_active: Color,
    pub btn_icon: Color,
    pub btn_disabled: Color,
    // Address bar & inputs
    pub field_bg: Color,
    pub field_hover_bg: Color,
    pub field_focus_bg: Color,
    pub field_border: Color,
    pub field_focus: Color,
    pub selection: Color,
    // Typography & semantics
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub accent_soft: Color,
    pub accent_text: Color,
    pub danger: Color,
    pub danger_soft: Color,
    pub success: Color,
    pub success_soft: Color,
    pub warning: Color,
    pub warning_soft: Color,
    // Popups, menus, dialogs
    pub popup_bg: Color,
    pub popup_border: Color,
    pub popup_hover: Color,
    pub popup_selected: Color,
    pub popup_sep: Color,
    pub shadow_color: Color,
    pub shadow_alpha: u8,
    // Scrollbar
    pub scrollbar_track: Color,
    pub scrollbar_thumb: Color,
    pub scrollbar_thumb_active: Color,
    // Tooltips & toasts
    pub tooltip_bg: Color,
    pub tooltip_border: Color,
    pub tooltip_text: Color,
    // Console & dev panels
    pub console_bg: Color,
    pub console_header: Color,
    pub console_border: Color,
    pub console_text: Color,
    pub console_muted: Color,
    pub console_error: Color,
    pub console_input_bg: Color,
    pub console_prompt: Color,
    // Built-in page surfaces
    pub page_bg: Color,
    pub card_bg: Color,
    pub card_hover: Color,
    pub card_border: Color,
}

impl Theme {
    pub const fn for_mode(mode: ThemeMode) -> Theme {
        match mode {
            ThemeMode::Dark => Theme::dark(),
            ThemeMode::Light => Theme::light(),
            ThemeMode::Slate => Theme::slate(),
        }
    }

    /// Default Beaver Dark palette (warm espresso surfaces + glowing amber-orange accent,
    /// matching `docs/branding/index.html`).
    pub const fn dark() -> Theme {
        Theme {
            mode: ThemeMode::Dark,
            is_dark: true,
            strip_bg: rgb(16, 12, 9),              // #100c09
            tab_active_bg: rgb(30, 22, 16),        // #1e1610
            tab_hover_bg: rgb(39, 28, 20),         // #271c14
            tab_sep: rgb(53, 37, 26),              // #35251a
            tab_drag_ring: rgb(254, 124, 4),       // #fe7c04
            toolbar_bg: rgb(30, 22, 16),           // #1e1610
            toolbar_line: rgb(47, 33, 23),         // #2f2117
            btn_hover: rgb(46, 33, 24),            // #2e2118
            btn_active: rgb(62, 44, 31),           // #3e2c1f
            btn_icon: rgb(203, 185, 168),          // #cbb9a8
            btn_disabled: rgb(107, 88, 73),        // #6b5849
            field_bg: rgb(19, 14, 10),             // #130e0a
            field_hover_bg: rgb(25, 18, 13),       // #19120d
            field_focus_bg: rgb(15, 10, 7),        // #0f0a07
            field_border: rgb(51, 36, 25),         // #332419
            field_focus: rgb(254, 124, 4),         // #fe7c04
            selection: rgb(92, 48, 18),            // #5c3012
            text: rgb(251, 244, 236),              // #fbf4ec
            muted: rgb(147, 125, 107),             // #937d6b
            accent: rgb(254, 124, 4),              // #fe7c04
            accent_soft: rgb(46, 27, 13),          // #2e1b0d
            accent_text: rgb(255, 166, 30),        // #ffa61e
            danger: rgb(248, 113, 113),            // #f87171
            danger_soft: rgb(68, 26, 24),          // #441a18
            success: rgb(56, 184, 124),            // #38b87c
            success_soft: rgb(19, 40, 29),         // #13281d
            warning: rgb(240, 164, 41),            // #f0a429
            warning_soft: rgb(54, 36, 14),         // #36240e
            popup_bg: rgb(31, 22, 16),             // #1f1610
            popup_border: rgb(78, 54, 38),         // #4e3626
            popup_hover: rgb(44, 31, 22),          // #2c1f16
            popup_selected: rgb(46, 27, 13),       // #2e1b0d
            popup_sep: rgb(54, 38, 27),            // #36261b
            shadow_color: rgb(0, 0, 0),
            shadow_alpha: 128,
            scrollbar_track: rgb(20, 14, 10),      // #140e0a
            scrollbar_thumb: rgb(78, 54, 38),      // #4e3626
            scrollbar_thumb_active: rgb(122, 85, 60),
            tooltip_bg: rgb(12, 8, 6),             // #0c0806
            tooltip_border: rgb(78, 54, 38),       // #4e3626
            tooltip_text: rgb(251, 244, 236),      // #fbf4ec
            console_bg: rgb(12, 8, 6),             // #0c0806
            console_header: rgb(25, 18, 13),       // #19120d
            console_border: rgb(54, 38, 27),       // #36261b
            console_text: rgb(251, 244, 236),      // #fbf4ec
            console_muted: rgb(147, 125, 107),     // #937d6b
            console_error: rgb(248, 134, 134),
            console_input_bg: rgb(25, 18, 13),     // #19120d
            console_prompt: rgb(255, 166, 30),     // #ffa61e
            page_bg: rgb(17, 12, 9),               // #110c09
            card_bg: rgb(31, 22, 16),              // #1f1610
            card_hover: rgb(39, 28, 20),           // #271c14
            card_border: rgb(54, 38, 27),          // #36261b
        }
    }

    /// Beaver Light palette (warm birch cream surfaces + deep amber-orange accent,
    /// matching `html[data-theme="light"]` in `docs/branding/index.html`).
    pub const fn light() -> Theme {
        Theme {
            mode: ThemeMode::Light,
            is_dark: false,
            strip_bg: rgb(236, 226, 213),          // #ece2d5
            tab_active_bg: rgb(250, 245, 238),     // #faf5ee
            tab_hover_bg: rgb(228, 216, 200),      // #e4d8c8
            tab_sep: rgb(211, 191, 168),           // #d3bfa8
            tab_drag_ring: rgb(235, 107, 0),       // #eb6b00
            toolbar_bg: rgb(250, 245, 238),        // #faf5ee
            toolbar_line: rgb(229, 216, 200),      // #e5d8c8
            btn_hover: rgb(243, 234, 223),         // #f3eadf
            btn_active: rgb(232, 219, 203),        // #e8dbcb
            btn_icon: rgb(87, 65, 49),             // #574131
            btn_disabled: rgb(186, 168, 152),      // #baa898
            field_bg: rgb(243, 234, 223),          // #f3eadf
            field_hover_bg: rgb(237, 226, 213),    // #ede2d5
            field_focus_bg: rgb(255, 255, 255),    // #ffffff
            field_border: rgb(211, 191, 168),      // #d3bfa8
            field_focus: rgb(235, 107, 0),         // #eb6b00
            selection: rgb(255, 223, 189),         // #ffdfbd
            text: rgb(34, 21, 12),                 // #22150c
            muted: rgb(127, 103, 85),              // #7f6755
            accent: rgb(235, 107, 0),              // #eb6b00
            accent_soft: rgb(255, 240, 223),       // #fff0df
            accent_text: rgb(201, 63, 0),          // #c93f00
            danger: rgb(197, 34, 31),
            danger_soft: rgb(253, 232, 232),
            success: rgb(27, 138, 87),             // #1b8a57
            success_soft: rgb(230, 246, 238),      // #e6f6ee
            warning: rgb(184, 110, 0),             // #b86e00
            warning_soft: rgb(254, 241, 214),      // #fef1d6
            popup_bg: rgb(255, 255, 255),          // #ffffff
            popup_border: rgb(211, 191, 168),      // #d3bfa8
            popup_hover: rgb(255, 251, 245),       // #fffbf5
            popup_selected: rgb(255, 240, 223),    // #fff0df
            popup_sep: rgb(229, 216, 200),         // #e5d8c8
            shadow_color: rgb(58, 28, 8),          // #3a1c08
            shadow_alpha: 42,
            scrollbar_track: rgb(243, 234, 223),   // #f3eadf
            scrollbar_thumb: rgb(191, 169, 146),
            scrollbar_thumb_active: rgb(142, 116, 92),
            tooltip_bg: rgb(27, 19, 14),           // #1b130e
            tooltip_border: rgb(78, 54, 38),       // #4e3626
            tooltip_text: rgb(251, 244, 236),      // #fbf4ec
            console_bg: rgb(27, 19, 14),           // #1b130e
            console_header: rgb(38, 27, 20),
            console_border: rgb(68, 49, 36),
            console_text: rgb(251, 244, 236),      // #fbf4ec
            console_muted: rgb(147, 125, 107),     // #937d6b
            console_error: rgb(248, 134, 134),
            console_input_bg: rgb(38, 27, 20),
            console_prompt: rgb(255, 166, 30),     // #ffa61e
            page_bg: rgb(250, 245, 238),           // #faf5ee
            card_bg: rgb(255, 255, 255),           // #ffffff
            card_hover: rgb(255, 251, 245),        // #fffbf5
            card_border: rgb(229, 216, 200),       // #e5d8c8
        }
    }

    /// Classic neutral light slate theme with Cobalt accent.
    pub const fn slate() -> Theme {
        Theme {
            mode: ThemeMode::Slate,
            is_dark: false,
            strip_bg: rgb(226, 230, 236),
            tab_active_bg: rgb(247, 248, 250),
            tab_hover_bg: rgb(213, 219, 228),
            tab_sep: rgb(198, 204, 214),
            tab_drag_ring: rgb(37, 99, 235),
            toolbar_bg: rgb(247, 248, 250),
            toolbar_line: rgb(218, 222, 230),
            btn_hover: rgb(228, 232, 239),
            btn_active: rgb(212, 218, 228),
            btn_icon: rgb(55, 65, 81),
            btn_disabled: rgb(180, 186, 196),
            field_bg: rgb(235, 238, 244),
            field_hover_bg: rgb(228, 232, 240),
            field_focus_bg: rgb(255, 255, 255),
            field_border: rgb(206, 212, 222),
            field_focus: rgb(37, 99, 235),
            selection: rgb(199, 222, 255),
            text: rgb(24, 28, 36),
            muted: rgb(96, 104, 118),
            accent: rgb(37, 99, 235),
            accent_soft: rgb(219, 234, 254),
            accent_text: rgb(29, 78, 216),
            danger: rgb(197, 34, 31),
            danger_soft: rgb(253, 232, 232),
            success: rgb(21, 128, 61),
            success_soft: rgb(220, 252, 231),
            warning: rgb(180, 83, 9),
            warning_soft: rgb(254, 243, 199),
            popup_bg: rgb(255, 255, 255),
            popup_border: rgb(212, 216, 224),
            popup_hover: rgb(241, 244, 249),
            popup_selected: rgb(219, 234, 254),
            popup_sep: rgb(232, 235, 240),
            shadow_color: rgb(15, 23, 42),
            shadow_alpha: 42,
            scrollbar_track: rgb(242, 244, 247),
            scrollbar_thumb: rgb(164, 171, 182),
            scrollbar_thumb_active: rgb(110, 118, 132),
            tooltip_bg: rgb(24, 28, 36),
            tooltip_border: rgb(48, 54, 66),
            tooltip_text: rgb(248, 250, 252),
            console_bg: rgb(24, 26, 31),
            console_header: rgb(31, 34, 41),
            console_border: rgb(54, 58, 68),
            console_text: rgb(224, 228, 236),
            console_muted: rgb(134, 142, 156),
            console_error: rgb(248, 134, 134),
            console_input_bg: rgb(34, 37, 45),
            console_prompt: rgb(125, 178, 255),
            page_bg: rgb(248, 249, 252),
            card_bg: rgb(255, 255, 255),
            card_hover: rgb(241, 245, 252),
            card_border: rgb(224, 228, 236),
        }
    }

    /// Shared CSS custom properties and base rules for internal `about:` pages.
    pub fn page_css(&self) -> String {
        let shadow = if self.is_dark { "0 6px 20px rgba(0,0,0,0.28)" } else { "0 6px 18px rgba(58,28,8,0.06)" };
        format!(
            "<style>\
            :root{{\
                --bg:{bg};--card:{card};--card-hover:{card_hover};--border:{border};\
                --text:{text};--muted:{muted};--accent:{accent};--accent-soft:{accent_soft};\
                --accent-text:{accent_text};--danger:{danger};--danger-soft:{danger_soft};\
                --success:{success};--success-soft:{success_soft};--field:{field};--shadow:{shadow};\
            }}\
            *{{box-sizing:border-box}}\
            body{{font-family:system-ui,-apple-system,'Segoe UI',sans-serif;background:var(--bg);color:var(--text);margin:0;padding:36px 24px 72px;line-height:1.5}}\
            .wrap{{max-width:860px;margin:0 auto}}\
            h1{{font-size:24px;font-weight:700;letter-spacing:-0.02em;margin:0 0 6px}}\
            h2{{font-size:13px;font-weight:600;text-transform:uppercase;letter-spacing:0.06em;color:var(--muted);margin:26px 0 10px}}\
            p,.muted{{color:var(--muted);font-size:13.5px;margin:4px 0}}\
            a{{color:var(--accent-text);text-decoration:none}}\
            .card{{background:var(--card);border:1px solid var(--border);border-radius:12px;padding:16px 18px;margin-bottom:12px;box-shadow:var(--shadow)}}\
            .row{{background:var(--card);border:1px solid var(--border);border-radius:10px;padding:12px 16px;margin:0 0 8px;box-shadow:var(--shadow)}}\
            .row b{{display:block;font-weight:600;margin-bottom:2px}}\
            .row a{{color:var(--accent-text);font-size:13px;margin-right:14px;font-weight:500}}\
            .failed{{color:var(--danger);font-size:13px;margin-top:4px}}\
            .banner{{background:var(--success-soft);color:var(--success);border:1px solid var(--success);border-radius:10px;padding:10px 14px;margin:12px 0 18px;font-size:13.5px;font-weight:500}}\
            .pill{{display:inline-block;padding:4px 10px;border-radius:999px;background:var(--accent-soft);color:var(--accent-text);font-size:12px;font-weight:600}}\
            .btn{{display:inline-block;background:var(--accent);color:#fff;border:0;border-radius:8px;padding:8px 16px;font-size:13.5px;font-weight:600;cursor:pointer}}\
            .btn-sec{{display:inline-block;background:var(--card);color:var(--text);border:1px solid var(--border);border-radius:8px;padding:7px 14px;font-size:13px;font-weight:500;cursor:pointer}}\
            input[type=text],select{{width:100%;background:var(--field);color:var(--text);border:1px solid var(--border);border-radius:8px;padding:8px 10px;font-size:14px}}\
            button{{background:var(--accent);color:#fff;border:0;border-radius:8px;padding:8px 16px;font-size:13.5px;font-weight:600;cursor:pointer;margin:4px 8px 4px 0}}\
            button.sec{{background:var(--card);color:var(--text);border:1px solid var(--border)}}\
            button.danger{{background:var(--danger-soft);color:var(--danger);border:1px solid var(--danger)}}\
            label{{display:block;margin:8px 0;font-size:14px}}\
            </style>",
            bg = hex(self.page_bg),
            card = hex(self.card_bg),
            card_hover = hex(self.card_hover),
            border = hex(self.card_border),
            text = hex(self.text),
            muted = hex(self.muted),
            accent = hex(self.accent),
            accent_soft = hex(self.accent_soft),
            accent_text = hex(self.accent_text),
            danger = hex(self.danger),
            danger_soft = hex(self.danger_soft),
            success = hex(self.success),
            success_soft = hex(self.success_soft),
            field = hex(self.field_bg),
            shadow = shadow,
        )
    }
}

/// Whether the user asked the system for less motion, for
/// `prefers-reduced-motion` (Media Queries 5). On Windows that is "Show
/// animations in Windows" turned off (`SPI_GETCLIENTAREAANIMATION`); other
/// systems report no preference yet. `SLOP_REDUCED_MOTION=1`/`0` overrides it.
pub fn system_prefers_reduced_motion() -> bool {
    if let Some(v) = std::env::var_os("SLOP_REDUCED_MOTION") {
        return !v.is_empty() && v != "0";
    }
    #[cfg(windows)]
    {
        const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SystemParametersInfoW(action: u32, param: u32, value: *mut std::ffi::c_void, ini: u32) -> i32;
        }
        let mut on: i32 = 1;
        // SAFETY: the action writes one BOOL to `on`.
        let ok = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&mut on as *mut i32).cast(), 0) };
        if ok != 0 {
            return on == 0;
        }
    }
    false
}
