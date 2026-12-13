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
    Arrive,
    Ahead(usize),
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
        use crate::app::{
            board::sample_track,
            motion::{Rows, Target},
        };
        let flip = matches!(scene, Scene::Flip(n) if i<n);
        let travel = matches!(scene, Scene::Travel(n) if i<n);
        let rows = Rows::default();
        let target = |index: usize, word: &str| Target {
            word: word.into(),
            label: word.into(),
            standing: None,
            station: Some((index.to_string(), index)),
        };
        let mut first = rows.at(String::new(), target(1, "WORKING"), true, false, 0);
        first.advance(0, true);
        let station = if travel { 2 } else { 1 };
        let word = if flip { "ROUND 123" } else { "WORKING" };
        let mut player = if matches!(scene, Scene::Arrive) {
            Rows::sample_arrival(target(3, word))
        } else {
            rows.at(
                String::new(),
                target(station, word),
                true,
                matches!(scene, Scene::Ahead(n) if i<n),
                0,
            )
        };
        let cycle = if flip { 6 } else { 8 };
        player.advance((frame % cycle) as u64, true);
        sample_track(r, rect(450., y - 22., 544., 44.), c, (line, ink), player);
        label(
            r,
            "12 min",
            rect(1010., y - 12., 88., 24.),
            style::MONO,
            c.muted,
        );
    }
}

// A changing number of quads or glyphs in the first row used to
// invalidate the following 49 rows too. Check the actual damage list.
#[test]
fn an_animated_row_does_not_damage_its_neighbours() {
    let bounds = rect(0., 0., 1120., 2464.);
    let mut r = iced::Renderer::new(style::UI, 14.0.into());
    for scene in [Scene::Flip(1), Scene::Travel(1), Scene::Ahead(1)] {
        let mut last = Vec::new();
        for frame in 0..9 {
            r.reset(bounds);
            board(&mut r, scene, frame, Colors::new(false));
            if frame > 0 {
                let regions = damage::diff(&last, r.layers(), |l| vec![l.bounds], Layer::damage);
                assert!(!regions.is_empty());
                assert!(
                    regions.iter().all(|d| d.y >= 64. && d.y + d.height <= 112.),
                    "{scene:?} frame {frame} damages other rows"
                );
            }
            last = r.layers().to_vec();
        }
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
                Scene::Arrive,
                Scene::Ahead(50),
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
