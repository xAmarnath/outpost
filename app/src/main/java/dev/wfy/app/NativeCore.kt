package dev.wfy.app

import org.json.JSONObject

/** Platform keystore storage stays native; protocol validation and crypto use Rust. */
object NativeCore {
    init { System.loadLibrary("outpost_native") }
    private external fun callNative(request: String): String

    fun call(request: JSONObject): JSONObject {
        val response = JSONObject(callNative(request.toString()))
        check(!response.has("error")) { response.optString("error", "Native operation failed") }
        return response.getJSONObject("ok")
    }
}
