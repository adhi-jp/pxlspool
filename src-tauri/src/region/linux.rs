use std::env;
use std::error::Error;

use x11rb::connection::Connection;
use x11rb::properties::WmHints;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ConnectionExt as _, CreateWindowAux, PropMode, Rectangle, VisualClass, Window,
    WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use crate::x11::stream::{self, X11Connection};

use super::Line;
use x11rb::image::{Image, PixelLayout};

x11rb::atom_manager! {
    GuideAtoms: GuideAtomsCookie {
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DND,
        _COMPTON_SHADOW,
    }
}

pub(super) struct Guide {
    connection: X11Connection,
    windows: Vec<Window>,
}

impl Guide {
    pub(super) fn show(lines: Vec<Line>) -> Result<Self, String> {
        let (connection, screen) = connect()?;
        let mut guide = Self {
            connection,
            windows: Vec::with_capacity(lines.len()),
        };
        guide
            .show_lines(screen, lines)
            .map_err(|error| format!("Could not show the X11 region guide: {error}"))?;
        Ok(guide)
    }

    fn show_lines(&mut self, screen: usize, lines: Vec<Line>) -> Result<(), Box<dyn Error>> {
        let conn = &self.connection;
        let screen = &conn.setup().roots[screen];
        let shape = conn.shape_query_version()?.reply()?;
        if (shape.major_version, shape.minor_version) < (1, 1) {
            return Err("X11 SHAPE 1.1 is required for click-through windows".into());
        }

        let atoms = GuideAtoms::new(conn)?.reply()?;
        let hints = WmHints {
            input: Some(false),
            ..WmHints::default()
        };
        for line in lines {
            let rect = rectangle(line.x, line.y, line.width, line.height)?;
            let window = conn.generate_id()?;
            let pixel = if line.white {
                screen.white_pixel
            } else {
                screen.black_pixel
            };
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                screen.root,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new()
                    .override_redirect(1)
                    .background_pixel(pixel),
            )?
            .check()?;
            self.windows.push(window);

            hints.set(conn, window)?.check()?;
            // Give compositors the window type used for drag feedback and disable Picom shadows.
            conn.change_property32(
                PropMode::REPLACE,
                window,
                atoms._NET_WM_WINDOW_TYPE,
                AtomEnum::ATOM,
                &[atoms._NET_WM_WINDOW_TYPE_DND],
            )?
            .check()?;
            conn.change_property32(
                PropMode::REPLACE,
                window,
                atoms._COMPTON_SHADOW,
                AtomEnum::CARDINAL,
                &[0],
            )?
            .check()?;
            conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, window, 0, 0, &[])?
                .check()?;
        }
        // Each window must already have an empty input region when it becomes visible.
        for &window in &self.windows {
            conn.map_window(window)?.check()?;
        }
        Ok(())
    }
}

impl Drop for Guide {
    fn drop(&mut self) {
        if self.windows.is_empty() {
            return;
        }
        for &window in &self.windows {
            if let Ok(request) = self.connection.destroy_window(window) {
                request.ignore_error();
            }
        }
        // Wait for the server to process the destroys before capture can start.
        // Closing this dedicated connection also releases its windows if synchronization fails.
        if let Err(error) = self.connection.sync() {
            log_error!("Could not synchronize X11 region guide removal: {error}");
        }
    }
}

fn connect() -> Result<(X11Connection, usize), String> {
    let display = env::var("DISPLAY")
        .ok()
        .filter(|display| !display.is_empty())
        .ok_or_else(|| "DISPLAY is not set. Start the app in an X11 session".to_string())?;
    stream::connect(&display).map_err(|error| format!("Could not connect to X11: {error}"))
}

fn rectangle(x: i32, y: i32, width: u32, height: u32) -> Result<Rectangle, &'static str> {
    let error = "The rectangle is outside the range of X11 coordinates";
    if width == 0 || height == 0 {
        return Err(error);
    }
    Ok(Rectangle {
        x: i16::try_from(x).map_err(|_| error)?,
        y: i16::try_from(y).map_err(|_| error)?,
        width: u16::try_from(width).map_err(|_| error)?,
        height: u16::try_from(height).map_err(|_| error)?,
    })
}

pub(super) struct Snapshot {
    pub(super) width: u32,
    pub(super) height: u32,
    image: Image<'static>,
    layout: PixelLayout,
}

impl Snapshot {
    pub(super) fn rgb(&self, x: u32, y: u32) -> [u8; 3] {
        let (r, g, b) = self.layout.decode(self.image.get_pixel(x as u16, y as u16));
        [(r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8]
    }
}

pub(super) fn snapshot(x: i32, y: i32, width: u32, height: u32) -> Result<Snapshot, String> {
    let rect = rectangle(x, y, width, height)?;
    let (conn, screen) = connect()?;
    let screen = &conn.setup().roots[screen];
    let (image, visual) = Image::get(&conn, screen.root, rect.x, rect.y, rect.width, rect.height)
        .map_err(|error| error.to_string())?;
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == visual && v.class == VisualClass::TRUE_COLOR)
        .ok_or("Unsupported X11 monitor pixel format")?;
    let layout = PixelLayout::from_visual_type(*visual).map_err(|e| e.to_string())?;
    Ok(Snapshot {
        width,
        height,
        image,
        layout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::InputFocus;

    #[test]
    #[ignore = "requires an isolated X11 display without a window manager (xvfb-run)"]
    fn x11_region_guide_pixels_input_and_removal() {
        let (conn, screen) = connect().unwrap();
        let screen = &conn.setup().roots[screen];
        let red = conn
            .alloc_color(screen.default_colormap, u16::MAX, 0, 0)
            .unwrap()
            .reply()
            .unwrap()
            .pixel;
        let under = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            under,
            screen.root,
            30,
            24,
            24,
            24,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().background_pixel(red),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(under).unwrap().check().unwrap();
        conn.set_input_focus(InputFocus::PARENT, under, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();

        let white = Line {
            x: 33,
            y: 27,
            width: 10,
            height: 1,
            white: true,
        };
        let black = Line {
            y: 28,
            white: false,
            ..white
        };
        let guide = Guide::show(vec![white, black]).unwrap();
        assert_eq!(conn.get_input_focus().unwrap().reply().unwrap().focus, under);
        assert_eq!(guide.windows.len(), 2);
        for &window in &guide.windows {
            let input = conn
                .shape_get_rectangles(window, SK::INPUT)
                .unwrap()
                .reply()
                .unwrap();
            assert!(input.rectangles.is_empty());
        }
        conn.warp_pointer(x11rb::NONE, screen.root, 0, 0, 0, 0, 33, 27)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(
            conn.query_pointer(screen.root).unwrap().reply().unwrap().child,
            under
        );

        let image = snapshot(30, 24, 24, 24).unwrap();
        assert_eq!((image.width, image.height), (24, 24));
        let sample = image.sample(0, 0);
        assert_eq!(&sample[..4], &[0, 0, 0, 0]);
        assert_eq!(&sample[840..844], &[255, 0, 0, 255]);
        assert_eq!(&image.sample(3, 3)[840..844], &[255, 255, 255, 255]);
        for index in 0..24 * 24 {
            let expected = match (index % 24, index / 24) {
                (3..=12, 3) => [255, 255, 255],
                (3..=12, 4) => [0, 0, 0],
                _ => [255, 0, 0],
            };
            assert_eq!(
                image.rgb(index % 24, index / 24),
                expected,
                "pixel at index {index}"
            );
        }

        let windows = guide.windows.clone();
        drop(guide);
        let children = conn.query_tree(screen.root).unwrap().reply().unwrap().children;
        assert!(windows.iter().all(|window| !children.contains(window)));
        let image = snapshot(30, 24, 24, 24).unwrap();
        assert!((0..24 * 24).all(|i| image.rgb(i % 24, i / 24) == [255, 0, 0]));
    }
}
