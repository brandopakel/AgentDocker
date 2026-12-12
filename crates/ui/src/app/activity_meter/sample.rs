//! Replay the software compositor with a retained frame and with a fresh
//! buffer (the Core Graphics backend reports age zero). Include building
//! layers, damage and raster. Exclude window presentation and OS scheduling.
use super::*;
use iced::advanced::text::{self, Renderer as _};
use iced_tiny_skia::{
    Layer,
    graphics::{Viewport, damage, text::font_system},
};

#[derive(Clone, Copy, Debug)]
enum Scene {
    Still,
    Clock,
    Flip(usize),
    Travel(usize),
    Working(usize),
}

fn rect(x: f32, y: f32, width: f32, height: f32) -> Rectangle {
    Rectangle {
        x,
        y,
        width,
        height,
    }
}

fn fill(r: &mut iced::Renderer, bounds: Rectangle, radius: f32, ink: Color) {
    r.fill_quad(
        renderer::Quad {
            bounds,
            border: Border::default().rounded(radius),
            ..Default::default()
        },
        ink,
    );
}

fn label(
    r: &mut iced::Renderer,
    content: impl Into<String>,
    bounds: Rectangle,
    font: iced::Font,
    ink: Color,
) {
    r.fill_text(
        text::Text {
            content: content.into(),
            bounds: bounds.size(),
            font,
            size: 14.0.into(),
            line_height: text::LineHeight::Absolute(16.0.into()),
            align_x: text::Alignment::Center,
            align_y: iced::alignment::Vertical::Center,
            shaping: text::Shaping::Basic,
            wrapping: text::Wrapping::None,
        },
        bounds.center(),
        ink,
        bounds,
    );
}

fn board(r: &mut iced::Renderer, scene: Scene, frame: usize, c: Colors) {
    let (black, white) = c.header();
    fill(r, rect(0., 0., 1120., 64.), 0., black);
    let seconds = if matches!(scene, Scene::Clock) {
        frame % 60
    } else {
        0
    };
    label(
        r,
        format!("12:00:{seconds:02}"),
        rect(1000., 12., 110., 40.),
        style::MONO,
        white,
    );
    let time = frame as f32 * FRAME.as_secs_f32();
    for i in 0..50 {
        let y = 88. + i as f32 * 48.;
        let (line, ink) = Colors::route(c.dark, i);
        fill(r, rect(0., y + 23., 1120., 1.), 0., c.line);
        let key = rect(12., y - 13., 78., 26.);
        fill(r, key, 13., line);
        label(r, format!("APP-{}", i + 1), key, style::HEADING, ink);
        label(
            r,
            "Build the next revision",
            rect(98., y - 14., 176., 28.),
            style::UI,
            c.text,
        );
        let working = matches!(scene, Scene::Working(n) if i < n);
        Meter {
            working,
            animate: working,
            ink: c.text,
            time: working.then_some(time),
        }
        .paint(r, rect(286., y - 15., 152., 30.));
        label(
            r,
            "R",
            rect(286., y - 15., 30., 30.),
            style::HEADING,
            c.text,
        );
        label(
            r,
            "Reviewer",
            rect(321., y - 12., 84., 24.),
            style::UI,
            c.text,
        );
        let progress = if matches!(scene, Scene::Travel(n) if i < n) {
            let phase = (time / 1.4) % 2.0;
            1.0 - (phase - 1.0).abs()
        } else {
            0.0
        };
        let x = 580. + 108. * progress;
        fill(r, rect(472., y - 3., 324., 6.), 0., c.line);
        fill(r, rect(472., y - 3., x - 472., 6.), 0., line);
        for station in 0..4 {
            let at = 472. + station as f32 * 108.;
            fill(r, rect(at - 9., y - 9., 18., 18.), 9., c.text);
            fill(r, rect(at - 5., y - 5., 10., 10.), 5., c.ground);
        }
        let train = rect(x - 19., y - 12., 38., 24.);
        fill(r, train, 7., c.text);
        fill(r, train.shrink(3.), 4., line);
        label(r, "R", train, style::HEADING, ink);
        for (j, ch) in "WORKING ".chars().enumerate() {
            let moving = matches!(scene, Scene::Flip(n) if i < n) && (frame / 2) % 8 == j;
            let height = if moving && frame.is_multiple_of(2) {
                6.
            } else {
                26.
            };
            let tile = rect(838. + j as f32 * 20., y - height / 2., 18., height);
            fill(r, tile, 2., black);
            label(
                r,
                if moving { 'X' } else { ch }.to_string(),
                tile,
                style::MONO_BOLD,
                white,
            );
            fill(r, rect(tile.x, y, 18., 1.), 0., c.muted);
        }
        label(
            r,
            "12 min",
            rect(1010., y - 12., 88., 24.),
            style::MONO,
            c.muted,
        );
    }
}

#[test]
#[ignore = "renderer timings, run in release with --nocapture"]
fn fifty_rows() {
    for font in style::FACES {
        font_system()
            .write()
            .unwrap()
            .load_font(std::borrow::Cow::Borrowed(font));
    }
    let c = Colors::new(false);
    for fresh in [false, true] {
        for scale in [1, 2] {
            let size = Size::new(1120 * scale, 2464 * scale);
            let viewport = Viewport::with_physical_size(size, scale as f32);
            let bounds = Rectangle::with_size(viewport.logical_size());
            let mut pixels = tiny_skia::Pixmap::new(size.width, size.height).unwrap();
            let mut mask = tiny_skia::Mask::new(size.width, size.height).unwrap();
            let mut r = iced::Renderer::new(style::UI, 14.0.into());
            for scene in [
                Scene::Still,
                Scene::Clock,
                Scene::Flip(1),
                Scene::Travel(1),
                Scene::Flip(50),
                Scene::Travel(50),
                Scene::Working(1),
                Scene::Working(8),
                Scene::Working(50),
            ] {
                let mut last: Vec<Layer> = Vec::new();
                let mut times = Vec::new();
                for frame in 0..112 {
                    let start = Instant::now();
                    r.reset(bounds);
                    board(&mut r, scene, frame, c);
                    let damage = if fresh {
                        pixels = tiny_skia::Pixmap::new(size.width, size.height).unwrap();
                        vec![bounds]
                    } else {
                        damage::diff(&last, r.layers(), |l| vec![l.bounds], Layer::damage)
                    };
                    let changed = !damage.is_empty();
                    last = r.layers().to_vec();
                    if changed {
                        r.draw(
                            &mut pixels.as_mut(),
                            &mut mask,
                            &viewport,
                            &damage::group(damage, bounds),
                            c.ground,
                        );
                    }
                    let elapsed = start.elapsed().as_secs_f64() * 1000.;
                    if frame >= 12 {
                        assert_eq!(changed, fresh || !matches!(scene, Scene::Still));
                        times.push(elapsed);
                    }
                }
                times.sort_by(f64::total_cmp);
                println!(
                    "fresh={fresh} {scale}x {scene:?} median {:.3} ms p95 {:.3} ms",
                    (times[49] + times[50]) / 2.,
                    times[94]
                );
            }
        }
    }
}
