//! First-launch setup: style, font, highlight, animation, layout and autosave, each applied live. Offered once
//! (until finished or skipped) and again from Help > Setup.

use super::*;

const AUTOSAVE: [(u32, &str); 4] = [(0, "Off"), (120, "2 min"), (300, "5 min"), (600, "10 min")];

impl AppState {
    pub fn open_setup(&mut self) {
        self.setup_open = true;
    }

    fn set_ui_style(&mut self, s: theme::Style) {
        theme::set_style(s);
        self.config.ui_style = s as u8;
        let f = if s == theme::Style::Standard { theme::Font::Sans } else { theme::Font::Pixel };
        self.set_ui_font(f);
    }

    pub(super) fn set_ui_font(&mut self, f: theme::Font) {
        theme::set_font(f);
        self.config.ui_font = f as u8;
        self.theme_dirty = true;
    }

    pub(super) fn setup_window(&mut self, ctx: &egui::Context) {
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        let step = if theme::animation() == 0 { 1.0 } else { dt / 0.2 };
        self.setup_k = if self.setup_open { (self.setup_k + step).min(1.0) } else { (self.setup_k - step).max(0.0) };
        if self.setup_k <= 0.0 {
            return;
        }
        let k = self.setup_k * self.setup_k * (3.0 - 2.0 * self.setup_k);
        let full = ctx.screen_rect();
        let mut done = false;
        egui::Area::new(egui::Id::new("setup")).order(egui::Order::Foreground).fixed_pos(full.min).show(ctx, |ui| {
            ui.allocate_exact_size(full.size(), Sense::click());
            ui.painter().rect_filled(full, 0.0, Color32::from_black_alpha((180.0 * k) as u8));
            ui.multiply_opacity(k);
            let size = vec2(760.0, 640.0).min(full.size() - vec2(48.0, 48.0));
            let r = Rect::from_center_size(full.center() + vec2(0.0, 16.0 * (1.0 - k)), size);
            let p = ui.painter().clone();
            let rad = theme::radius_card() as f32;
            theme::glow(&p, r, Color32::BLACK, 0.6, 40);
            p.rect_filled(r, rad, theme::PANEL);
            p.rect_stroke(r, rad, Stroke::new(theme::WINDOW_STROKE, theme::BORDER_STRONG), egui::StrokeKind::Inside);
            let mut body = ui.new_child(UiBuilder::new().max_rect(r.shrink(24.0)).layout(Layout::top_down(Align::Min)));
            done = self.setup_body(&mut body);
        });
        if done {
            self.config.setup_done = true;
            self.config.save();
            self.setup_open = false;
        }
        if self.setup_open || self.setup_k > 0.0 {
            ctx.request_repaint();
        }
    }

    fn setup_body(&mut self, ui: &mut egui::Ui) -> bool {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.label(RichText::new("WELCOME TO SHARDSTROKE").size(14.0).color(theme::TEXT));
        ui.label(RichText::new("SET UP YOUR WORKSPACE. EVERYTHING CAN BE CHANGED LATER IN SETTINGS.").size(8.0).color(theme::TEXT_DIM));
        ui.add_space(10.0);
        let label_w = 120.0;
        let row = |ui: &mut egui::Ui, title: &str, h: f32, add: &mut dyn FnMut(&mut egui::Ui)| {
            ui.horizontal(|ui| {
                let (lr, _) = ui.allocate_exact_size(vec2(label_w, h), Sense::hover());
                ui.painter().text(pos2(lr.min.x, lr.min.y + 10.0), Align2::LEFT_CENTER, title, FontId::proportional(10.0), theme::TEXT_DIM);
                ui.vertical(|ui| add(ui));
            });
            ui.add_space(8.0);
        };

        let mut pick_style = None;
        row(ui, "STYLE", 120.0, &mut |ui| {
            ui.horizontal(|ui| {
                for (s, name, desc) in [
                    (theme::Style::Pixel, "PIXEL", "Square shapes, pixel font, ASCII effects"),
                    (theme::Style::Standard, "STANDARD", "Rounded shapes, plain font, plain motion"),
                ] {
                    let (cr, resp) = ui.allocate_exact_size(vec2(270.0, 116.0), Sense::click());
                    let on = theme::style() == s;
                    let h = ui.ctx().animate_bool_with_time(resp.id, resp.hovered() || on, theme::anim(0.16));
                    let p = ui.painter();
                    let rad = theme::radius() as f32;
                    p.rect_filled(cr, rad, theme::PANEL_ALT);
                    p.rect_stroke(cr, rad, Stroke::new(1.0 + on as u8 as f32, w::mix(theme::BORDER, theme::accent(), h)), egui::StrokeKind::Inside);
                    style_preview(p, Rect::from_min_size(cr.min + vec2(12.0, 12.0), vec2(110.0, 92.0)), s);
                    p.text(pos2(cr.min.x + 136.0, cr.min.y + 24.0), Align2::LEFT_CENTER, name, FontId::proportional(12.0), theme::TEXT);
                    let g = p.layout(desc.to_uppercase(), FontId::proportional(8.0), theme::TEXT_DIM, 120.0);
                    p.galley(pos2(cr.min.x + 136.0, cr.min.y + 40.0), g, theme::TEXT_DIM);
                    if resp.clicked() {
                        pick_style = Some(s);
                    }
                    ui.add_space(10.0);
                }
            });
        });
        if let Some(s) = pick_style {
            self.set_ui_style(s);
        }

        let fonts = [(theme::Font::Pixel, "Pixel"), (theme::Font::Mono, "Mono"), (theme::Font::Sans, "Sans")];
        let mut pick_font = None;
        row(ui, "FONT", 26.0, &mut |ui| {
            let items: Vec<(&str, bool, &str)> = fonts.iter().map(|(_, n)| (*n, true, "")).collect();
            let (sr, _) = ui.allocate_exact_size(vec2(270.0, 26.0), Sense::hover());
            let cur = fonts.iter().position(|(f, _)| *f == theme::font()).unwrap_or(0);
            if let Some(i) = w::segmented_at(ui, sr, &items, cur) {
                pick_font = Some(fonts[i].0);
            }
            ui.label(RichText::new("The quick brown fox jumps over the lazy dog  0123456789").size(10.0).color(theme::TEXT));
        });
        if let Some(f) = pick_font {
            self.set_ui_font(f);
        }

        let mut pick_accent = None;
        row(ui, "HIGHLIGHT", 26.0, &mut |ui| {
            ui.horizontal(|ui| {
                let cur = theme::accent_rgb();
                for (name, rgb) in theme::ACCENT_PRESETS {
                    let (sr, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
                    let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    let rad = theme::radius() as f32;
                    if cur == rgb {
                        theme::glow(ui.painter(), sr.shrink(2.0), col, 0.5, 6);
                    }
                    ui.painter().rect_filled(sr.shrink(3.0), rad, col);
                    if cur == rgb {
                        ui.painter().rect_stroke(sr.shrink(1.0), rad, Stroke::new(2.0, Color32::WHITE), egui::StrokeKind::Inside);
                    }
                    if resp.on_hover_text(name).clicked() {
                        pick_accent = Some(rgb);
                    }
                }
                ui.add_space(8.0);
                let mut c = Color32::from_rgb(cur[0], cur[1], cur[2]);
                if ui.color_edit_button_srgba(&mut c).on_hover_text("Custom color").changed() {
                    pick_accent = Some([c.r(), c.g(), c.b()]);
                }
            });
        });
        if let Some(rgb) = pick_accent {
            theme::set_accent(rgb);
            self.config.highlight = Some(rgb);
            self.theme_dirty = true;
        }

        row(ui, "ANIMATION", 26.0, &mut |ui| {
            let (sr, _) = ui.allocate_exact_size(vec2(270.0, 26.0), Sense::hover());
            if let Some(i) = w::segmented_at(ui, sr, &[("Off", true, ""), ("Basic", true, ""), ("Advanced", true, "")], self.config.animation as usize) {
                self.config.animation = i as u8;
                theme::set_animation(i as u8);
                self.theme_dirty = true;
            }
            let note = if theme::style() == theme::Style::Pixel {
                "BASIC: FADES AND SLIDES. ADVANCED: ALSO ASCII RAIN, WIPES AND ROLLING TEXT."
            } else {
                "BASIC: FADES AND SLIDES. ADVANCED: ALSO THE ROLLING START TEXT (NO ASCII EFFECTS IN THIS STYLE)."
            };
            ui.label(RichText::new(note).size(8.0).color(theme::TEXT_DISABLED));
        });

        row(ui, "LAYOUT", 26.0, &mut |ui| {
            let (sr, _) = ui.allocate_exact_size(vec2(270.0, 26.0), Sense::hover());
            if let Some(i) = w::segmented_at(ui, sr, &[("Default", true, ""), ("Focused", true, "")], self.setup_layout as usize) {
                self.setup_layout = i as u8;
                self.dock = if i == 0 { dock::default_layout() } else { dock::focused_layout() };
            }
            let note = if self.setup_layout == 0 {
                "SETS AND HISTORY LEFT, ASSETS AND LOG BELOW, LAYERS AND PROPERTIES RIGHT."
            } else {
                "ONE COLUMN ON THE RIGHT; THE OTHER WINDOWS OPEN FROM THE STRIP."
            };
            ui.label(RichText::new(note).size(8.0).color(theme::TEXT_DISABLED));
            let mut lock = self.config.lock_layout;
            if w::checkbox(ui, &mut lock, "Lock layout").clicked() {
                self.config.lock_layout = lock;
            }
        });

        row(ui, "AUTOSAVE", 26.0, &mut |ui| {
            let (sr, _) = ui.allocate_exact_size(vec2(270.0, 26.0), Sense::hover());
            let items: Vec<(&str, bool, &str)> = AUTOSAVE.iter().map(|(_, n)| (*n, true, "")).collect();
            let cur = AUTOSAVE.iter().position(|(s, _)| *s == self.config.autosave_secs).unwrap_or(0);
            if let Some(i) = w::segmented_at(ui, sr, &items, cur) {
                self.config.autosave_secs = AUTOSAVE[i].0;
            }
        });

        let mut done = false;
        let bottom = ui.max_rect().max;
        let start = Rect::from_min_max(bottom - vec2(120.0, 30.0), bottom);
        let skip = Rect::from_min_max(pos2(start.min.x - 104.0, start.min.y), pos2(start.min.x - 8.0, start.max.y));
        if ui.put(skip, egui::Button::new(RichText::new("SKIP").size(10.0))).on_hover_text("Keep the defaults").clicked() {
            done = true;
        }
        let rad = theme::radius() as f32;
        let sresp = ui.interact(start, ui.id().with("setup_start"), Sense::click());
        let h = ui.ctx().animate_bool_with_time(sresp.id, sresp.hovered(), theme::anim(0.16));
        theme::glow(ui.painter(), start, theme::accent(), 0.2 + 0.3 * h, 8);
        ui.painter().rect_filled(start, rad, w::mix(theme::accent(), theme::accent_hover(), h));
        ui.painter().text(start.center(), Align2::CENTER_CENTER, "START", FontId::proportional(10.0), Color32::WHITE);
        if sresp.clicked() {
            done = true;
        }
        done
    }
}

/// A tiny window in the given style: title strip, a list row, a slider and a button.
fn style_preview(p: &egui::Painter, r: Rect, s: theme::Style) {
    let (rc, rw) = if s == theme::Style::Standard { (6.0, 3.0) } else { (0.0, 0.0) };
    p.rect_filled(r, rc, theme::PANEL);
    p.rect_stroke(r, rc, Stroke::new(if s == theme::Style::Pixel { 2.0 } else { 1.0 }, theme::BORDER_STRONG), egui::StrokeKind::Inside);
    let head = Rect::from_min_size(r.min + vec2(2.0, 2.0), vec2(r.width() - 4.0, 14.0));
    p.rect_filled(head, if rc > 0.0 { egui::CornerRadius { nw: 4, ne: 4, sw: 0, se: 0 } } else { egui::CornerRadius::ZERO }, theme::PANEL_ALT);
    let row = Rect::from_min_size(r.min + vec2(8.0, 24.0), vec2(r.width() - 16.0, 14.0));
    p.rect_filled(row, rw, theme::SELECTED);
    p.rect_filled(Rect::from_min_size(row.min, vec2(2.0, row.height())), 0.0, theme::accent());
    let bar = Rect::from_min_size(r.min + vec2(8.0, 48.0), vec2(r.width() - 16.0, 6.0));
    if s == theme::Style::Pixel {
        w::blocks(p, bar, 0.6, theme::accent(), theme::SLIDER_TRACK);
    } else {
        p.rect_filled(bar, 3.0, theme::SLIDER_TRACK);
        p.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * 0.6, bar.height())), 3.0, theme::accent());
    }
    let btn = Rect::from_min_size(r.min + vec2(8.0, 64.0), vec2(48.0, 18.0));
    p.rect_filled(btn, rw, theme::accent());
}
