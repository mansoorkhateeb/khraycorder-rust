//! Keeps khraycorder on the integrated GPU on hybrid (Optimus) laptops.
//!
//! Measured 2026-12-13 after a Windows reinstall: with no per-app GPU
//! preference, the NVIDIA driver put this process on the 940MX and DXGI then
//! listed the laptop panel under the NVIDIA adapter. Desktop Duplication and
//! our zero-copy path need the adapter that really drives the panel (Intel),
//! so every recording failed with `WrongAdapter`. Windows' per-app "Power
//! saving" preference (Settings > Display > Graphics, stored in the registry
//! value set here) puts the panel back on the Intel adapter.
//!
//! We only add the value when the user has none for this exe: a choice they
//! made in Settings is left alone. Must run before the first DXGI call.

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

const KEY: &str = r"Software\Microsoft\DirectX\UserGpuPreferences";
const POWER_SAVING: &str = "GpuPreference=1;";

/// What `ensure_power_saving` did, for the log.
pub enum GpuPref {
    /// We set "Power saving" for this exe.
    Set,
    /// The user already chose something for this exe (the stored value).
    Existing(String),
    Failed(String),
}

pub fn ensure_power_saving() -> GpuPref {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return GpuPref::Failed(e.to_string()),
    };
    let key = HSTRING::from(KEY);
    let name = HSTRING::from(exe.as_os_str());

    let mut buf = [0u16; 128];
    let mut len = std::mem::size_of_val(&buf) as u32;
    // SAFETY: valid strings; the buffer and its byte length live for the call.
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    if found == ERROR_SUCCESS {
        let chars = (len as usize / 2).min(buf.len());
        let value = String::from_utf16_lossy(&buf[..chars]);
        return GpuPref::Existing(value.trim_end_matches('\0').to_string());
    }

    let data: Vec<u16> = POWER_SAVING.encode_utf16().chain(Some(0)).collect();
    // SAFETY: valid strings; `data` is a NUL-terminated UTF-16 string whose
    // byte length is passed.
    let set = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &key,
            PCWSTR(name.as_ptr()),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            (data.len() * 2) as u32,
        )
    };
    if set == ERROR_SUCCESS {
        GpuPref::Set
    } else {
        GpuPref::Failed(format!("RegSetKeyValueW: {set:?}"))
    }
}
