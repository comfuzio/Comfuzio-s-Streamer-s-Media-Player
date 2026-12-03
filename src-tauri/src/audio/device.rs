use cpal::traits::{DeviceTrait, HostTrait};

use crate::error::{AppError, AppResult};
use crate::model::OutputDevice;

/// Human-readable device name, matching what cpal 0.16's `name()` returned so
/// output devices saved in settings by name keep matching.
///
/// On Windows, cpal 0.17's `name()` is the short endpoint description
/// ("Speakers"), which is ambiguous: two endpoints such as "Speakers (HyperX
/// Cloud III S Wireless)" and "Speakers (NVIDIA Broadcast)" would collapse into
/// one entry. The full FriendlyName that 0.16 returned is the first `extended`
/// line, so prefer it there.
fn device_name(device: &cpal::Device) -> Option<String> {
    let description = device.description().ok()?;
    #[cfg(windows)]
    if let Some(friendly) = description.extended().first().filter(|s| !s.trim().is_empty()) {
        return Some(friendly.clone());
    }
    Some(description.name().to_string())
}

pub fn list_output_devices() -> AppResult<Vec<OutputDevice>> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().as_ref().and_then(device_name);
    let mut out: Vec<OutputDevice> = Vec::new();
    for device in host.output_devices().map_err(|e| AppError::Audio(e.to_string()))? {
        let Some(name) = device_name(&device) else { continue };
        if out.iter().any(|d| d.name == name) {
            continue;
        }
        out.push(OutputDevice { is_default: default_name.as_deref() == Some(name.as_str()), name });
    }
    Ok(out)
}

/// Opens the named device, falling back to the system default if it is gone.
pub fn open_output_device(name: Option<&str>) -> AppResult<cpal::Device> {
    let host = cpal::default_host();
    if let Some(wanted) = name {
        if let Ok(mut devices) = host.output_devices() {
            if let Some(d) = devices.find(|d| device_name(d).as_deref() == Some(wanted)) {
                return Ok(d);
            }
        }
        tracing::warn!(device = wanted, "configured output device not found; using system default");
    }
    host.default_output_device().ok_or_else(|| AppError::Audio("no audio output device available".into()))
}
