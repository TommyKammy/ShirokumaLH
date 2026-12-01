//! wasmの入口。JSは `shirokuma_alloc` で要求の領域を取り、UTF-8のJSONを書いて `shirokuma_call` を呼ぶ。
//! 戻り値は応答の位置（上位32ビット）と長さ（下位32ビット）。JSは読んだ後に `shirokuma_free` で返す。
//!
//! wasmのインスタンスは1つの状態（[`Account`]）を持つ。DOはインスタンスごとに1つのアカウント（正本か写し）を持つ。
#![allow(unsafe_code)]

use std::cell::RefCell;

use crate::account::Account;

thread_local! {
    static ACCOUNT: RefCell<Account> = RefCell::new(Account::new());
}

#[unsafe(no_mangle)]
pub extern "C" fn shirokuma_alloc(len: usize) -> *mut u8 {
    let mut buf = vec![0u8; len].into_boxed_slice();
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// # Safety
/// `ptr` と `len` は `shirokuma_alloc` か `shirokuma_call` が返した組であること。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn shirokuma_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: 同じ長さのBox<[u8]>から作った領域を返してもらう。
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) });
}

/// # Safety
/// `ptr` は `shirokuma_alloc(len)` が返した領域で、JSONを書き込んであること。この関数が領域を解放する。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn shirokuma_call(ptr: *mut u8, len: usize) -> u64 {
    // SAFETY: shirokuma_alloc(len) が返した領域。
    let request = unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) };
    let response = ACCOUNT.with(|a| crate::call(&mut a.borrow_mut(), &request));
    let out = serde_json::to_vec(&response)
        .unwrap_or_else(|_| br#"{"error":{"code":"INTERNAL_ERROR"}}"#.to_vec())
        .into_boxed_slice();
    let out_len = out.len() as u64;
    let out_ptr = Box::into_raw(out) as *mut u8 as usize as u64;
    (out_ptr << 32) | out_len
}
