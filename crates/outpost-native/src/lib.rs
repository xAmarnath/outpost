//! Shared JSON bridge. Secrets remain in the platform keystores; values cross only
//! for the duration of a call. Returned C strings belong to this library.
use base64::{Engine, engine::general_purpose::STANDARD};
use outpost_core::pairing;
use serde_json::{Value, json};
use std::ffi::{CStr, CString, c_char};

const MAX_REQUEST: usize = 64 * 1024;

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing string field: {name}"))
}

fn dispatch(request: &str) -> Result<Value, String> {
    if request.len() > MAX_REQUEST {
        return Err("Native request is too large".into());
    }
    let value: Value = serde_json::from_str(request).map_err(|_| "Invalid native request JSON")?;
    match field(&value, "op")? {
        "pairing_derive" => {
            let keys = pairing::derive_pairing_keys(field(&value, "phrase")?)
                .map_err(|e| e.to_string())?;
            Ok(json!({"pairId":keys.pair_id,"key":STANDARD.encode(keys.profile_key)}))
        }
        "pairing_invitation" => {
            let invitation =
                pairing::pairing_invitation(field(&value, "relay")?, field(&value, "phrase")?)
                    .map_err(|e| e.to_string())?;
            Ok(json!({"invitation":invitation}))
        }
        "pairing_parse" => {
            let invitation = pairing::parse_pairing_invitation(field(&value, "invitation")?)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(invitation).map_err(|e| e.to_string())
        }
        "pairing_decrypt" => {
            let raw = STANDARD
                .decode(field(&value, "key")?)
                .map_err(|_| "Invalid pairing key")?;
            let key: [u8; 32] = raw.try_into().map_err(|_| "Invalid pairing key length")?;
            let profile = pairing::decrypt_profile(
                field(&value, "hostId")?,
                field(&value, "pairId")?,
                &key,
                field(&value, "sealed")?,
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(profile).map_err(|e| e.to_string())
        }
        _ => Err("Unknown native operation".into()),
    }
}

/// The envelope never exposes panic payloads or request contents.
pub fn call_json(request: &str) -> String {
    let result = std::panic::catch_unwind(|| dispatch(request));
    match result {
        Ok(Ok(value)) => json!({"ok":value}),
        Ok(Err(error)) => json!({"error":error}),
        Err(_) => json!({"error":"Native operation failed"}),
    }
    .to_string()
}

/// Call the shared core with a UTF-8 JSON request.
///
/// # Safety
/// `request` must be null or point to a valid NUL-terminated UTF-8 string for
/// the duration of this call. Free the result once with `outpost_native_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn outpost_native_call(request: *const c_char) -> *mut c_char {
    let response = if request.is_null() {
        "{\"error\":\"Null native request\"}".to_string()
    } else {
        // SAFETY: The caller supplies a valid C string as documented above.
        match unsafe { CStr::from_ptr(request) }.to_str() {
            Ok(request) => call_json(request),
            Err(_) => "{\"error\":\"Native request must be UTF-8\"}".to_string(),
        }
    };
    // JSON serialization escapes embedded NUL bytes.
    CString::new(response)
        .expect("JSON contains no literal NUL")
        .into_raw()
}

/// Release a response returned by `outpost_native_call`.
///
/// # Safety
/// `response` must be null or an unfreed pointer returned by this library.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn outpost_native_free(response: *mut c_char) {
    if !response.is_null() {
        // SAFETY: Ownership is transferred back exactly once by the caller.
        drop(unsafe { CString::from_raw(response) });
    }
}

#[cfg(target_os = "android")]
mod android;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_rejects_malformed_and_unknown_requests() {
        for request in ["{", "{}", r#"{"op":"unknown"}"#] {
            assert!(
                serde_json::from_str::<Value>(&call_json(request)).unwrap()["error"].is_string()
            );
        }
    }

    #[test]
    fn c_abi_allocates_utf8_and_releases_response() {
        let request = CString::new(r#"{"op":"pairing_invitation","relay":"https://example.com/relay","phrase":"0123456789abcdef0123456789abcdef"}"#).unwrap();
        // SAFETY: Both pointers meet the ownership contracts of the C ABI.
        unsafe {
            let response = outpost_native_call(request.as_ptr());
            let value: Value =
                serde_json::from_str(CStr::from_ptr(response).to_str().unwrap()).unwrap();
            outpost_native_free(response);
            assert!(
                value["ok"]["invitation"]
                    .as_str()
                    .unwrap()
                    .starts_with("outpost://pair#")
            );
            let null_response = outpost_native_call(std::ptr::null());
            assert!(
                CStr::from_ptr(null_response)
                    .to_str()
                    .unwrap()
                    .contains("Null native request")
            );
            outpost_native_free(null_response);
        }
    }

    #[test]
    fn invitation_round_trip_through_native_contract() {
        let response: Value = serde_json::from_str(&call_json(&json!({"op":"pairing_invitation","relay":"https://example.com/relay","phrase":"0123456789abcdef0123456789abcdef"}).to_string())).unwrap();
        let decoded: Value = serde_json::from_str(&call_json(
            &json!({"op":"pairing_parse","invitation":response["ok"]["invitation"]}).to_string(),
        ))
        .unwrap();
        assert_eq!(decoded["ok"]["relay"], "https://example.com/relay");
        assert_eq!(decoded["ok"]["phrase"], "0123456789abcdef0123456789abcdef");
    }
}
