//! Reusable application fixture with simulated time and input.

use std::path::Path;
use std::{rc::Rc, time::Duration};

use waft_embedder::test_support::drawn_pixels;
use waft_embedder::{
    Offset, PointerChange, PointerData, PointerDataPacket, PointerDeviceKind, TargetPlatform,
    slices,
};
use waft_foundation::{App, AppCell};
use waft_gestures::GestureBinding;
use waft_rendering::RenderParagraph;
use waft_scheduler::SchedulerBinding;
use waft_test::{IMPLICIT_VIEW_ID, MockClipboard, TestPlatform, TestView};
use waft_widgets::{AnyElement, WidgetsBinding};

/// Mounts an arbitrary application with simulated time and pointer input.
pub struct Fixture {
    /// Application arena and scheduler checkpoints.
    pub cell: Rc<AppCell>,

    /// Headless view, which keeps the last scene drawn into it.
    pub view: Rc<TestView>,

    /// The view's size in physical pixels.
    pub size: [u32; 2],

    /// Simulated event timestamp.
    pub at: Duration,

    /// Gesture identifiers increase on each down, as in the engine converter.
    next_pointer: i64,

    /// Identifier of the current touch gesture, shared with manually constructed packets.
    pub touch_pointer: i64,
}

impl Fixture {
    /// Mounts whatever `run` starts, for a test of one control.
    pub fn with_root(size: [u32; 2], run: impl FnOnce(&mut App)) -> Self {
        let view = Rc::new(TestView::new(size[0] as f64, size[1] as f64));
        let platform = TestPlatform::new()
            .on(TargetPlatform::MacOS)
            .with_view(view.clone())
            .with_clipboard(Rc::new(MockClipboard::new()))
            .with_system_fonts();
        let cell = AppCell::with_platform(Rc::new(platform));
        {
            let mut app = cell.borrow_mut();
            waft_painting::PaintingBinding::instance(&mut app).install_platform_fonts(&mut app);
            run(&mut app);
        }
        cell.elapse(Duration::ZERO);
        let mut result = Self {
            cell,
            view,
            size,
            at: Duration::ZERO,
            next_pointer: 0,
            touch_pointer: 0,
        };
        result.pump();
        result
    }

    /// Runs ten 20 ms frames, processing microtasks between frame phases.
    pub fn pump(&mut self) {
        for _ in 0..10 {
            self.at += Duration::from_millis(20);
            let views = [IMPLICIT_VIEW_ID];
            SchedulerBinding::handle_begin_frame(
                &mut self.cell.borrow_mut(),
                &views,
                Some(self.at),
            );
            self.cell.checkpoint();
            SchedulerBinding::handle_draw_frame(&mut self.cell.borrow_mut(), &views);
            self.cell.checkpoint();
        }
    }

    /// Enumerates painted subtrees while excluding descendants of Offstage widgets.
    fn onstage_elements(&self) -> Vec<AnyElement> {
        let mut app = self.cell.borrow_mut();
        let root = WidgetsBinding::instance(&mut app)
            .root_element(&app)
            .unwrap();
        let mut elements = vec![root];
        let mut index = 0;
        while index < elements.len() {
            let element = elements[index];
            let offstage = waft_widgets::downcast_widget::<waft_widgets::Offstage>(
                element.widget(&app).as_ref(),
            )
            .is_some_and(|widget| widget.offstage);
            if !offstage {
                elements.extend(element.children(&app));
            }
            index += 1;
        }
        elements
    }

    /// Finds the center of the first onstage text label.
    pub fn find(&self, text: &str) -> Offset {
        let elements = self.onstage_elements();
        let app = self.cell.borrow();
        for element in elements {
            if let Some(object) = element.render_object(&app)
                && let Some(paragraph) = object.downcast::<RenderParagraph>(&app)
                && paragraph.text(&app).to_plain_text(true, true) == text
            {
                let object = object.as_box().unwrap();
                let size = object.size(&app);
                return object.local_to_global(
                    &app,
                    Offset::new(size.width() / 2.0, size.height() / 2.0),
                    None,
                );
            }
        }
        panic!("missing label {text}")
    }

    /// Sends a touch event at the fixture timestamp.
    pub fn send(&mut self, change: PointerChange, point: Offset) {
        if change == PointerChange::Down {
            self.next_pointer += 1;
            self.touch_pointer = self.next_pointer;
        }
        let mut app = self.cell.borrow_mut();
        GestureBinding::instance(&mut app).handle_pointer_data_packet(
            &mut app,
            PointerDataPacket::new(vec![PointerData {
                change,
                kind: PointerDeviceKind::Touch,
                time_stamp: self.at,
                pointer_identifier: self.touch_pointer,
                physical_x: point.dx(),
                physical_y: point.dy(),
                ..Default::default()
            }]),
        );
        drop(app);
        self.cell.checkpoint();
    }

    /// Taps a text label and pumps the resulting frames.
    pub fn tap(&mut self, text: &str) {
        let p = self.find(text);
        self.send(PointerChange::Down, p);
        self.at += Duration::from_millis(20);
        self.send(PointerChange::Up, p);
        self.pump();
    }

    /// Draws the last frame over white, checks it, and optionally writes it under
    /// EDGED_CAPTURE_DIR.
    pub fn capture(&self, name: &str) {
        let scene = self.view.last_scene().expect("a frame was drawn");
        let picture = slices(&scene, |_| None).picture_with_room();
        let mut pixels = drawn_pixels(picture, self.size);
        assert_eq!(pixels.len(), (self.size[0] * self.size[1] * 4) as usize);
        for pixel in pixels.as_chunks_mut::<4>().0 {
            *pixel = over_white(*pixel);
        }
        if let Ok(dir) = std::env::var("EDGED_CAPTURE_DIR") {
            let dir = Path::new(&dir);
            std::fs::create_dir_all(dir).unwrap();
            write_png(&dir.join(format!("{name}.png")), self.size, &pixels);
        }
    }
}

/// A straight-alpha pixel composited over opaque white.
fn over_white([r, g, b, a]: [u8; 4]) -> [u8; 4] {
    let over = |c: u8| ((c as u32 * a as u32 + 255 * (255 - a as u32) + 127) / 255) as u8;
    [over(r), over(g), over(b), 255]
}

/// Writes a captured RGBA image.
fn write_png(path: &Path, size: [u32; 2], rgba: &[u8]) {
    let file = std::fs::File::create(path).expect("create png");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), size[0], size[1]);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(rgba).unwrap();
}
