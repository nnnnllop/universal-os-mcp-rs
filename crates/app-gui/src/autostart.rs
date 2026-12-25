//! Windows HKCU Run autostart management (zero admin rights required).

use anyhow::Result;

#[cfg(windows)]
use anyhow::{Context, bail};
#[cfg(windows)]
use windows::Win32::Foundation::ERROR_SUCCESS;
#[cfg(windows)]
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
#[cfg(windows)]
use windows::core::PCWSTR;

#[cfg(windows)]
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const VALUE_NAME: &str = "UniversalOSMCP";

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns `true` if `HKCU\...\Run\UniversalOSMCP` exists.
pub fn is_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        let subkey_w = to_wide(RUN_SUBKEY);
        let name_w = to_wide(VALUE_NAME);
        // SAFETY: Queries a single HKCU Run value with a minimal read handle and closes it immediately.
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE,
                &mut hkey,
            ) != ERROR_SUCCESS
            {
                return false;
            }
            let mut data_len = 0u32;
            let status = RegQueryValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                None,
                None,
                None,
                Some(&mut data_len),
            );
            let _ = RegCloseKey(hkey);
            status == ERROR_SUCCESS && data_len > 0
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Enable or disable autostart on Windows sign-in for the current executable path.
pub fn set_autostart_enabled(enabled: bool, minimized: bool) -> Result<()> {
    #[cfg(windows)]
    {
        let subkey_w = to_wide(RUN_SUBKEY);
        let name_w = to_wide(VALUE_NAME);
        // SAFETY: Opens HKCU Run with query+set rights, writes or deletes the single app value, and closes the key.
        unsafe {
            let mut hkey = HKEY::default();
            let open_st = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut hkey,
            );
            if open_st != ERROR_SUCCESS {
                bail!("RegOpenKeyExW(HKCU Run) failed with code {}", open_st.0);
            }

            let res = if enabled {
                let exe = std::env::current_exe().context("failed to resolve current exe path")?;
                let quoted = if minimized {
                    format!("\"{}\" --minimized", exe.display())
                } else {
                    format!("\"{}\"", exe.display())
                };
                let val_w = to_wide(&quoted);
                let byte_slice = std::slice::from_raw_parts(
                    val_w.as_ptr().cast::<u8>(),
                    val_w.len() * std::mem::size_of::<u16>(),
                );
                let st = RegSetValueExW(
                    hkey,
                    PCWSTR(name_w.as_ptr()),
                    Some(0),
                    REG_SZ,
                    Some(byte_slice),
                );
                if st == ERROR_SUCCESS {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("RegSetValueExW failed with code {}", st.0))
                }
            } else {
                let st = RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr()));
                // Ignore ERROR_FILE_NOT_FOUND (2) when already disabled.
                if st == ERROR_SUCCESS || st.0 == 2 {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("RegDeleteValueW failed with code {}", st.0))
                }
            };

            let _ = RegCloseKey(hkey);
            res
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (enabled, minimized);
        Ok(())
    }
}
