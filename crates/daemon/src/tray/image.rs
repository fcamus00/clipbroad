//! The tray icon's pictures: one per [`IconState`], each a black shape on a transparent 64x64 PNG
//! in `crates/daemon/assets/tray` (rendered from the SVG next to it by `render.sh`). Only the
//! alpha channel is read, so each OS paints the shape in the color that suits its bar.

use std::io::Cursor;

use anyhow::{Context, Result, ensure};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::menu::IconState;

const SIZE: u32 = 64;

/// The shape of `state`, painted in `color`.
pub fn new(state: IconState, color: [u8; 3]) -> Result<Icon> {
    let [red, green, blue] = color;
    let rgba = alpha(png(state))?
        .into_iter()
        .flat_map(|alpha| [red, green, blue, alpha])
        .collect();
    Icon::from_rgba(rgba, SIZE, SIZE).context("cannot build the icon image")
}

/// Starts the icon with `image`. macOS draws it as a template: from the alpha channel alone, in
/// the menu bar's color for its light or dark appearance.
pub fn build_with(builder: TrayIconBuilder, image: Icon) -> TrayIconBuilder {
    #[cfg(target_os = "macos")]
    return builder.with_icon_templated(image);
    #[cfg(not(target_os = "macos"))]
    builder.with_icon(image)
}

/// Replaces the picture of `tray`, as a template on macOS like [`build_with`].
pub fn set(tray: &TrayIcon, image: Icon) -> Result<()> {
    #[cfg(target_os = "macos")]
    tray.set_icon_templated(Some(image))?;
    #[cfg(not(target_os = "macos"))]
    tray.set_icon(Some(image))?;
    Ok(())
}

fn png(state: IconState) -> &'static [u8] {
    match state {
        IconState::Attention => include_bytes!("../../assets/tray/attention.png"),
        IconState::Paused => include_bytes!("../../assets/tray/paused.png"),
        IconState::Disconnected => include_bytes!("../../assets/tray/disconnected.png"),
        IconState::Update => include_bytes!("../../assets/tray/update.png"),
        IconState::Connected => include_bytes!("../../assets/tray/connected.png"),
        IconState::Setup => include_bytes!("../../assets/tray/setup.png"),
    }
}

/// The alpha of each pixel of a `SIZE` x `SIZE` PNG, row by row.
fn alpha(png: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = png::Decoder::new(Cursor::new(png));
    // 8 bits per sample, palettes expanded.
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().context("cannot read the icon PNG")?;
    let size = reader
        .output_buffer_size()
        .context("the icon PNG is too large")?;
    let mut buffer = vec![0; size];
    let info = reader
        .next_frame(&mut buffer)
        .context("cannot decode the icon PNG")?;
    ensure!(
        info.width == SIZE && info.height == SIZE,
        "the icon PNG is {}x{}, not {SIZE}x{SIZE}",
        info.width,
        info.height
    );
    ensure!(
        matches!(
            info.color_type,
            png::ColorType::GrayscaleAlpha | png::ColorType::Rgba
        ),
        "the icon PNG has no alpha channel"
    );
    // Alpha is the last sample of each pixel.
    let pixels = buffer[..info.buffer_size()].chunks_exact(info.color_type.samples());
    Ok(pixels.filter_map(|pixel| pixel.last().copied()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATES: [IconState; 6] = [
        IconState::Attention,
        IconState::Paused,
        IconState::Disconnected,
        IconState::Update,
        IconState::Connected,
        IconState::Setup,
    ];

    #[test]
    fn every_state_has_a_shape_of_its_own() {
        let shapes: Vec<_> = STATES
            .iter()
            .map(|state| alpha(png(*state)).expect("the embedded PNG decodes"))
            .collect();
        for (state, shape) in STATES.iter().zip(&shapes) {
            assert_eq!(shape.len(), 64 * 64, "{state:?}");
            // The logo covers about 40% of the square: not blank, not a filled square.
            let covered = shape.iter().filter(|alpha| **alpha > 0x80).count();
            assert!(
                (1000..2600).contains(&covered),
                "{state:?} covers {covered}"
            );
        }
        for (i, shape) in shapes.iter().enumerate() {
            for (j, other) in shapes.iter().enumerate().skip(i + 1) {
                assert_ne!(shape, other, "{:?} and {:?}", STATES[i], STATES[j]);
            }
        }
    }

    #[test]
    fn rejects_a_picture_without_alpha() {
        let mut gray = Vec::new();
        let mut encoder = png::Encoder::new(&mut gray, SIZE, SIZE);
        encoder.set_color(png::ColorType::Grayscale);
        let mut writer = encoder.write_header().expect("header");
        writer
            .write_image_data(&[0; (SIZE * SIZE) as usize])
            .expect("pixels");
        writer.finish().expect("end");
        let error = alpha(&gray).expect_err("no alpha channel");
        assert_eq!(error.to_string(), "the icon PNG has no alpha channel");
    }

    #[test]
    fn paints_every_state() {
        for state in STATES {
            new(state, [0x2f, 0x7d, 0xe1]).expect("the icon builds");
        }
    }
}
