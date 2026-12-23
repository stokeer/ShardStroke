//! The app's icons: glyphs of a small font built from Iconify icons by `tools/gen_icons.py`; the logo is drawn.

use egui::{pos2, Align2, Color32, FontFamily, FontId, Painter, Rect, Shape, Stroke};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Brush,
    Eraser,
    Cube,
    PolyFill,
    Smudge,
    Clone,
    Picker,
    Select,
    Bake,
    Camera,
    Eye,
    EyeOff,
    Folder,
    ChevronRight,
    ChevronDown,
    ChevronUp,
    Reset,
    Menu,
    Plus,
    Trash,
    Wand,
    Mask,
    Bucket,
    Sphere,
    Close,
    Maximize,
    Export,
    Display,
    Shader,
    Environment,
    History,
    Assets,
    Pressure,
    Lazy,
    Symmetry,
    Pause,
    Alpha,
    Stencil,
    Material,
    Dropper,
    Anchor,
    /// Post-processing (tone mapping / exposure) switch of the viewport.
    PostFx,
    /// Keep a transient panel open (pushpin).
    Pin,
    /// Exchange two values (two opposite arrows).
    Swap,
    /// Layers window: three stacked sheets.
    Layers,
    /// Properties window: three sliders.
    Sliders,
    /// Texture set list: a 2 x 2 grid.
    Grid,
    /// Log window: a console with a prompt.
    Terminal,
    /// The app's shard (logo).
    Shard,
    /// Graph bar: fit in view (four corners).
    Fit,
    /// Magnifier: find.
    Search,
    /// Nodes aligned on a line.
    Align,
    /// Magnet: snap to the grid.
    Magnet,
    /// A curved link between two pins.
    Link,
    /// A picture: node thumbnails.
    Picture,
    /// A dot grid: the graph's background.
    Dots,
    /// A titled box: frame.
    Frame,
}

/// Draw `icon` fitted into `r` (square-ish) with colour `c`.
pub fn draw(p: &Painter, r: Rect, icon: Icon, c: Color32) {
    let side = r.width().min(r.height());
    if let Some(g) = crate::icon_glyphs::glyph(icon) {
        p.text(r.center(), Align2::CENTER_CENTER, g, FontId::new(side, FontFamily::Name("icons".into())), c);
        return;
    }
    // the logo: a hexagon with a triangular notch, 140 x 201.68 design units
    let min = r.center() - egui::Vec2::splat(side * 0.5);
    let k = side / 201.68;
    let q = |x: f32, y: f32| pos2(min.x + (x + (201.68 - 140.0) * 0.5) * k, min.y + y * k);
    p.add(Shape::convex_polygon(vec![q(70.0, 0.0), q(140.0, 70.0), q(111.0, 178.23), q(70.0, 201.68), q(29.0, 178.23), q(0.0, 70.0)], c, Stroke::NONE));
    p.add(Shape::convex_polygon(vec![q(75.0, 25.0), q(115.0, 58.0), q(86.0, 69.5)], crate::theme::BG_VIEWPORT, Stroke::NONE));
}
