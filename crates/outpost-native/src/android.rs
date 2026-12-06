use jni::{
    JNIEnv,
    objects::{JObject, JString},
    sys::jstring,
};

/// JNI owns the input and returned local references for this call.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wfy_app_NativeCore_callNative(
    mut env: JNIEnv,
    _receiver: JObject,
    request: JString,
) -> jstring {
    let response = match env.get_string(&request) {
        Ok(value) => super::call_json(&String::from(value)),
        Err(_) => return std::ptr::null_mut(), // JNI exception remains pending.
    };
    match env.new_string(response) {
        Ok(value) => value.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}
