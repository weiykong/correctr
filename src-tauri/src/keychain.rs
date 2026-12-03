//! Login-keychain items for API keys.
//!
//! Uses the generic-password Keychain API (`SecKeychain*`). It is deprecated
//! in favor of `SecItem`, but it is the API that still stores a secret in the
//! login keychain for an ad-hoc signed app (no Developer ID, no keychain
//! access group). The user may be prompted again after an update because the
//! code signature changed. Callers must not log the secret.

#![cfg(target_os = "macos")]

use crate::secrets::{SecretStore, KEYCHAIN_SERVICE};
use std::os::raw::{c_char, c_void};

const ERR_SUCCESS: i32 = 0;
const ERR_USER_CANCELED: i32 = -128;
const ERR_DUPLICATE: i32 = -25299;
const ERR_AUTH_FAILED: i32 = -25293;
const ERR_NOT_FOUND: i32 = -25300;
const ERR_INTERACTION: i32 = -25308;

#[link(name = "Security", kind = "framework")]
extern "C" {
    fn SecKeychainFindGenericPassword(
        keychain_or_array: *const c_void,
        service_name_length: u32,
        service_name: *const c_char,
        account_name_length: u32,
        account_name: *const c_char,
        password_length: *mut u32,
        password_data: *mut *mut u8,
        item_ref: *mut *mut c_void,
    ) -> i32;

    fn SecKeychainAddGenericPassword(
        keychain: *const c_void,
        service_name_length: u32,
        service_name: *const c_char,
        account_name_length: u32,
        account_name: *const c_char,
        password_length: u32,
        password_data: *const c_void,
        item_ref: *mut *mut c_void,
    ) -> i32;

    fn SecKeychainItemModifyAttributesAndData(
        item_ref: *mut c_void,
        attr_list: *const c_void,
        length: u32,
        data: *const c_void,
    ) -> i32;

    fn SecKeychainItemDelete(item_ref: *mut c_void) -> i32;

    fn SecKeychainItemFreeContent(attr_list: *mut c_void, data: *mut c_void) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

pub struct KeychainStore;

struct Item(*mut c_void);

impl Drop for Item {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}

fn len_u32(bytes: &[u8]) -> Result<u32, String> {
    u32::try_from(bytes.len()).map_err(|_| "Keychain value is too long".to_string())
}

fn keychain_err(op: &str, account: &str, status: i32) -> String {
    let why = match status {
        ERR_USER_CANCELED => "the Keychain prompt was cancelled",
        ERR_AUTH_FAILED => "the Keychain denied access",
        ERR_INTERACTION => "the Keychain is locked",
        ERR_DUPLICATE => "the Keychain item already exists",
        _ => "the Security framework returned an error",
    };
    format!("Keychain {op} failed for {account}: {why} (OSStatus {status})")
}

fn service_bytes() -> &'static [u8] {
    KEYCHAIN_SERVICE.as_bytes()
}

fn account_bytes(account: &str) -> Result<&[u8], String> {
    if account.as_bytes().contains(&0) {
        return Err("Keychain account contains a NUL byte".into());
    }
    Ok(account.as_bytes())
}

/// Look up the item. The password bytes are freed here; callers that need the
/// secret use [`copy_secret`].
fn find_item(account: &str) -> Result<Option<Item>, String> {
    let service = service_bytes();
    let account_b = account_bytes(account)?;
    let mut password_len = 0u32;
    let mut password: *mut u8 = std::ptr::null_mut();
    let mut item: *mut c_void = std::ptr::null_mut();
    let status = unsafe {
        SecKeychainFindGenericPassword(
            std::ptr::null(),
            len_u32(service)?,
            service.as_ptr() as *const c_char,
            len_u32(account_b)?,
            account_b.as_ptr() as *const c_char,
            &mut password_len,
            &mut password,
            &mut item,
        )
    };
    if !password.is_null() {
        unsafe { SecKeychainItemFreeContent(std::ptr::null_mut(), password as *mut c_void) };
    }
    if status == ERR_NOT_FOUND {
        if !item.is_null() {
            unsafe { CFRelease(item) };
        }
        return Ok(None);
    }
    if status != ERR_SUCCESS {
        if !item.is_null() {
            unsafe { CFRelease(item) };
        }
        return Err(keychain_err("lookup", account, status));
    }
    if item.is_null() {
        return Err(format!("Keychain lookup for {account} returned no item"));
    }
    Ok(Some(Item(item)))
}

fn copy_secret(account: &str) -> Result<Option<String>, String> {
    let service = service_bytes();
    let account_b = account_bytes(account)?;
    let mut password_len = 0u32;
    let mut password: *mut u8 = std::ptr::null_mut();
    let mut item: *mut c_void = std::ptr::null_mut();
    let status = unsafe {
        SecKeychainFindGenericPassword(
            std::ptr::null(),
            len_u32(service)?,
            service.as_ptr() as *const c_char,
            len_u32(account_b)?,
            account_b.as_ptr() as *const c_char,
            &mut password_len,
            &mut password,
            &mut item,
        )
    };
    // Only trust the buffer after success. On failure the outputs are undefined,
    // so free a non-null pointer and do not read it.
    if status != ERR_SUCCESS {
        if !password.is_null() {
            unsafe { SecKeychainItemFreeContent(std::ptr::null_mut(), password as *mut c_void) };
        }
        if !item.is_null() {
            unsafe { CFRelease(item) };
        }
        if status == ERR_NOT_FOUND {
            return Ok(None);
        }
        return Err(keychain_err("read", account, status));
    }
    let secret = if password.is_null() {
        None
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(password, password_len as usize) }.to_vec();
        unsafe { SecKeychainItemFreeContent(std::ptr::null_mut(), password as *mut c_void) };
        Some(bytes)
    };
    if !item.is_null() {
        unsafe { CFRelease(item) };
    }
    let Some(bytes) = secret else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("Keychain item for {account} is not valid UTF-8"))?;
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

fn modify(item: &Item, account: &str, secret: &[u8]) -> Result<(), String> {
    let status = unsafe {
        SecKeychainItemModifyAttributesAndData(
            item.0,
            std::ptr::null(),
            len_u32(secret)?,
            secret.as_ptr() as *const c_void,
        )
    };
    if status == ERR_SUCCESS {
        Ok(())
    } else {
        Err(keychain_err("update", account, status))
    }
}

fn add_secret(account: &str, secret: &[u8]) -> Result<(), String> {
    let service = service_bytes();
    let account_b = account_bytes(account)?;
    let status = unsafe {
        SecKeychainAddGenericPassword(
            std::ptr::null(),
            len_u32(service)?,
            service.as_ptr() as *const c_char,
            len_u32(account_b)?,
            account_b.as_ptr() as *const c_char,
            len_u32(secret)?,
            secret.as_ptr() as *const c_void,
            std::ptr::null_mut(),
        )
    };
    if status == ERR_SUCCESS {
        return Ok(());
    }
    if status == ERR_DUPLICATE {
        if let Some(item) = find_item(account)? {
            return modify(&item, account, secret);
        }
    }
    Err(keychain_err("create", account, status))
}

impl SecretStore for KeychainStore {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        copy_secret(account)
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), String> {
        if secret.as_bytes().contains(&0) {
            return Err("API key contains a NUL byte".into());
        }
        let bytes = secret.as_bytes();
        if let Some(item) = find_item(account)? {
            modify(&item, account, bytes)
        } else {
            add_secret(account, bytes)
        }
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        let Some(item) = find_item(account)? else {
            return Ok(());
        };
        let status = unsafe { SecKeychainItemDelete(item.0) };
        if status == ERR_SUCCESS || status == ERR_NOT_FOUND {
            Ok(())
        } else {
            Err(keychain_err("delete", account, status))
        }
    }
}
