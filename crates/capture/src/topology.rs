//! Plain-data description of adapters and outputs, and the pure selection
//! logic. No FFI here, so it is unit-testable without a GPU.

use std::fmt;

use crate::CaptureError;

pub const VENDOR_INTEL: u32 = 0x8086;
pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_MICROSOFT: u32 = 0x1414;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    Unspecified,
    Identity,
    Rotate90,
    Rotate180,
    Rotate270,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[derive(Debug, Clone)]
pub struct OutputInfo {
    /// GDI device name, e.g. `\\.\DISPLAY1`.
    pub name: String,
    pub rect: Rect,
    pub attached: bool,
    pub rotation: Rotation,
}

impl OutputInfo {
    /// The primary monitor is the one whose desktop origin is (0, 0).
    pub fn is_primary(&self) -> bool {
        self.attached && self.rect.left == 0 && self.rect.top == 0
    }
}

#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub luid: u64,
    pub dedicated_video_memory: u64,
    pub shared_system_memory: u64,
    /// Software rasterizer (Microsoft Basic Render Driver). Never used.
    pub software: bool,
    pub outputs: Vec<OutputInfo>,
}

impl AdapterInfo {
    pub fn vendor_name(&self) -> &'static str {
        match self.vendor_id {
            VENDOR_INTEL => "Intel",
            VENDOR_NVIDIA => "NVIDIA",
            VENDOR_AMD => "AMD",
            VENDOR_MICROSOFT => "Microsoft",
            _ => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSelector {
    /// The output at desktop origin (0, 0).
    Primary,
    /// Index into [`attached_outputs`] numbering (what `--list` prints).
    Index(usize),
}

impl fmt::Display for OutputSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Primary => f.write_str("the primary display"),
            Self::Index(n) => write!(f, "output #{n}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub adapter: usize,
    pub output: usize,
}

/// Attached outputs on hardware adapters, in enumeration order. Position in
/// this sequence is the user-facing output number.
pub fn attached_outputs(adapters: &[AdapterInfo]) -> impl Iterator<Item = Selection> + '_ {
    adapters
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.software)
        .flat_map(|(ai, a)| {
            a.outputs
                .iter()
                .enumerate()
                .filter(|(_, o)| o.attached)
                .map(move |(oi, _)| Selection {
                    adapter: ai,
                    output: oi,
                })
        })
}

/// Picks the output to capture and the adapter that owns it. On Optimus the
/// display outputs only enumerate under the Intel adapter, so "the adapter
/// that owns the output" is the iGPU. An NVIDIA-owned output is fine on a
/// desktop whose card has NVENC (`allow_nvidia`); without NVENC (940MX) it
/// means Windows put us on the wrong GPU, and is refused.
pub fn select(
    adapters: &[AdapterInfo],
    selector: OutputSelector,
    allow_nvidia: bool,
) -> Result<Selection, CaptureError> {
    let found = match selector {
        OutputSelector::Primary => {
            attached_outputs(adapters).find(|s| adapters[s.adapter].outputs[s.output].is_primary())
        }
        OutputSelector::Index(n) => attached_outputs(adapters).nth(n),
    };
    let selection = found.ok_or_else(|| CaptureError::OutputNotFound(selector.to_string()))?;

    let adapter = &adapters[selection.adapter];
    if adapter.vendor_id == VENDOR_NVIDIA && !allow_nvidia {
        return Err(CaptureError::WrongAdapter {
            name: adapter.name.clone(),
            vendor_id: adapter.vendor_id,
        });
    }
    Ok(selection)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, left: i32, top: i32, attached: bool) -> OutputInfo {
        OutputInfo {
            name: name.into(),
            rect: Rect {
                left,
                top,
                right: left + 1920,
                bottom: top + 1080,
            },
            attached,
            rotation: Rotation::Identity,
        }
    }

    fn adapter(
        name: &str,
        vendor_id: u32,
        software: bool,
        outputs: Vec<OutputInfo>,
    ) -> AdapterInfo {
        AdapterInfo {
            name: name.into(),
            vendor_id,
            device_id: 0,
            luid: 0,
            dedicated_video_memory: 0,
            shared_system_memory: 0,
            software,
            outputs,
        }
    }

    /// What DXGI reports on the target laptop (HD 620 + 940MX Optimus).
    fn optimus() -> Vec<AdapterInfo> {
        vec![
            adapter(
                "Intel(R) HD Graphics 620",
                VENDOR_INTEL,
                false,
                vec![output(r"\\.\DISPLAY1", 0, 0, true)],
            ),
            adapter("NVIDIA GeForce 940MX", VENDOR_NVIDIA, false, vec![]),
            adapter(
                "Microsoft Basic Render Driver",
                VENDOR_MICROSOFT,
                true,
                vec![],
            ),
        ]
    }

    #[test]
    fn optimus_primary_picks_intel() {
        let a = optimus();
        let s = select(&a, OutputSelector::Primary, false).unwrap();
        assert_eq!(
            s,
            Selection {
                adapter: 0,
                output: 0
            }
        );
        assert_eq!(a[s.adapter].vendor_id, VENDOR_INTEL);
    }

    #[test]
    fn index_numbering_skips_detached_and_software() {
        let mut a = optimus();
        a[0].outputs.push(output(r"\\.\DISPLAY2", 1920, 0, false));
        a[0].outputs.push(output(r"\\.\DISPLAY3", 1920, 0, true));
        a[2].outputs.push(output(r"\\.\DISPLAY9", 0, 0, true));

        let numbered: Vec<_> = attached_outputs(&a).collect();
        assert_eq!(
            numbered,
            vec![
                Selection {
                    adapter: 0,
                    output: 0
                },
                Selection {
                    adapter: 0,
                    output: 2
                },
            ]
        );
        assert_eq!(
            select(&a, OutputSelector::Index(1), false).unwrap(),
            Selection {
                adapter: 0,
                output: 2
            }
        );
    }

    #[test]
    fn out_of_range_index_is_an_error() {
        let a = optimus();
        assert!(matches!(
            select(&a, OutputSelector::Index(5), false),
            Err(CaptureError::OutputNotFound(_))
        ));
    }

    #[test]
    fn nvidia_owned_output_needs_nvenc() {
        let a = vec![adapter(
            "NVIDIA GeForce 940MX",
            VENDOR_NVIDIA,
            false,
            vec![output(r"\\.\DISPLAY1", 0, 0, true)],
        )];
        assert!(matches!(
            select(&a, OutputSelector::Primary, false),
            Err(CaptureError::WrongAdapter { .. })
        ));
        assert!(select(&a, OutputSelector::Primary, true).is_ok());
    }

    /// A Ryzen desktop: one NVIDIA card, no integrated GPU.
    #[test]
    fn desktop_nvidia_is_selected() {
        let a = vec![
            adapter(
                "NVIDIA GeForce RTX 2060",
                VENDOR_NVIDIA,
                false,
                vec![output(r"\\.\DISPLAY1", 0, 0, true)],
            ),
            adapter(
                "Microsoft Basic Render Driver",
                VENDOR_MICROSOFT,
                true,
                vec![],
            ),
        ];
        let s = select(&a, OutputSelector::Primary, true).unwrap();
        assert_eq!(a[s.adapter].vendor_id, VENDOR_NVIDIA);
    }

    #[test]
    fn no_primary_is_an_error() {
        let mut a = optimus();
        a[0].outputs[0].rect.left = 100;
        assert!(matches!(
            select(&a, OutputSelector::Primary, false),
            Err(CaptureError::OutputNotFound(_))
        ));
    }
}
