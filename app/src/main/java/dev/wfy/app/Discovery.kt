package dev.wfy.app

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.*
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.TimeUnit

fun discoveryRelay(value: String): String {
    var text = value.trim().replaceFirst(Regex("^wss://"), "https://")
    if (!text.contains("://")) text = "https://$text"
    val url = text.toHttpUrl()
    require(url.isHttps && url.username.isEmpty() && url.password.isEmpty() && url.query == null && url.fragment == null) { "Use an HTTPS relay address without credentials or a query" }
    var path = url.encodedPath.trimEnd('/')
    if (path.endsWith("/laptop") || path.endsWith("/phone")) path = path.substringBeforeLast('/')
    if (path.isBlank()) path = "/.well-known/outpost-relay"
    return url.newBuilder().encodedPath(path).build().toString().trimEnd('/')
}

fun readPairingInvitation(value: String): Pair<String, String> {
    val json = NativeCore.call(obj("op" to "pairing_parse", "invitation" to value))
    return discoveryRelay(json.getString("relay")) to json.getString("phrase")
}

data class PairedHost(val relay: String, val pairId: String, val key: String, val profile: String, val online: Boolean = false, val lastSeen: Long = 0, val error: String = "") {
    val details get() = JSONObject(profile)
    val id get() = details.getString("hostId")
    val name get() = details.getString("name")
    val identity get() = "$relay|$id"
    fun json() = obj("relay" to relay, "pairId" to pairId, "key" to key, "profile" to profile, "lastSeen" to lastSeen)
    fun connection(previous: ConnectionConfig): ConnectionConfig {
        val data = details
        val url = relay.toHttpUrl()
        val phone = url.newBuilder().addPathSegment("phone").addQueryParameter("host", id).build().toString().replaceFirst("https://", "wss://")
        return previous.copy(host = url.host, port = url.port.toString(), user = data.getString("user"), password = data.getString("token"), token = data.getString("token"), useKey = false, key = "", passphrase = "", backendHost = "127.0.0.1", backendPort = data.getString("backendPort"), relayUrl = phone, relayAccess = pairId, pairedHostId = id, pairedPublicKey = data.getString("publicKey"), hostLabel = name)
    }
}

class HostDiscovery(private val vault: Vault, private val scope: CoroutineScope, private val automaticConnect: (PairedHost) -> Unit) {
    var hosts by mutableStateOf<List<PairedHost>>(emptyList()); private set
    var loading by mutableStateOf(false); private set
    var pairing by mutableStateOf(false); private set
    var error by mutableStateOf<String?>(null); private set
    var autoConnect by mutableStateOf(false); private set
    private var lastHost = ""
    private var revision = 0
    private val client = OkHttpClient.Builder().connectTimeout(8, TimeUnit.SECONDS).readTimeout(10, TimeUnit.SECONDS).callTimeout(15, TimeUnit.SECONDS).followRedirects(false).followSslRedirects(false).build()

    init {
        runCatching {
            val saved = JSONObject(vault.read("paired-hosts") ?: "{}")
            hosts = saved.optJSONArray("hosts")?.objects().orEmpty().take(32).map { PairedHost(it.getString("relay"), it.getString("pairId"), it.getString("key"), it.getString("profile"), lastSeen = it.optLong("lastSeen")) }
            autoConnect = saved.optBoolean("autoConnect"); lastHost = saved.optString("lastHost")
        }.onFailure { error = "Saved laptop pairings could not be read. Pair your laptop again." }
        scope.launch { refreshNow(); if (autoConnect) hosts.firstOrNull { it.identity == lastHost && it.online }?.let(automaticConnect) }
    }
    private fun persist() {
        runCatching { vault.write("paired-hosts", obj("hosts" to JSONArray().apply { hosts.forEach { put(it.json()) } }, "autoConnect" to autoConnect, "lastHost" to lastHost).toString()) }.onFailure { error = "Pairing changes could not be saved securely. Try again." }
    }
    fun setAutomatic(value: Boolean) { autoConnect = value; persist() }
    fun selected(host: PairedHost) { lastHost = host.identity; persist() }
    fun forget(host: PairedHost) { revision++; hosts = hosts.filterNot { it.identity == host.identity }; if (lastHost == host.identity) lastHost = ""; persist() }
    fun refresh() { scope.launch { refreshNow() } }
    private suspend fun query(relay: String, ids: List<String>): List<JSONObject> {
        val request = Request.Builder().url("$relay/discover").post(obj("ids" to JSONArray(ids)).toString().toRequestBody("application/json".toMediaType())).build()
        return JSONArray(executeRequest(client, request)).objects()
    }
    private fun decrypt(relay: String, pairId: String, key: String, record: JSONObject): PairedHost {
        require(record.getString("pairId") == pairId) { "Pairing identity does not match" }
        val id = record.getString("hostId")
        val profile = NativeCore.call(obj("op" to "pairing_decrypt", "hostId" to id, "pairId" to pairId, "key" to key, "sealed" to record.getString("sealed"))).toString()
        return PairedHost(relay, pairId, key, profile, record.optBoolean("online"), record.optLong("lastSeen"))
    }
    fun pair(relayInput: String, phraseInput: String, done: () -> Unit) {
        if (pairing) return
        pairing = true; error = null
        scope.launch {
            try {
                val relay = discoveryRelay(relayInput)
                val (pairId, key) = withContext(Dispatchers.Default) {
                    val keys = NativeCore.call(obj("op" to "pairing_derive", "phrase" to phraseInput))
                    keys.getString("pairId") to keys.getString("key")
                }
                val records = query(relay, listOf(pairId))
                require(records.size == 1) { "Laptop not found. Start hosting with discovery enabled, or check the pairing code." }
                val host = withContext(Dispatchers.Default) { decrypt(relay, pairId, key, records.single()) }
                require(hosts.size < 32 || hosts.any { it.identity == host.identity }) { "You can save up to 32 laptops. Forget one before adding another." }
                revision++; hosts = hosts.filterNot { it.identity == host.identity } + host; persist(); done()
            } catch (e: CancellationException) { throw e }
            catch (e: Exception) { error = e.message ?: "Pairing failed. Check the relay and code." }
            finally { pairing = false }
        }
    }
    private suspend fun refreshNow() {
        if (loading || hosts.isEmpty()) return
        loading = true
        val snapshot = hosts; val generation = revision
        try {
            val updated = coroutineScope {
                snapshot.groupBy { it.relay }.map { (relay, group) -> async {
                    try {
                        val records = query(relay, group.map { it.pairId }).associateBy { it.getString("pairId") }
                        group.map { host ->
                            val record = records[host.pairId]
                            if (record == null) host.copy(online = false, error = "Pairing expired. Pair this laptop again.")
                            else runCatching { decrypt(relay, host.pairId, host.key, record).also { require(it.id == host.id) } }
                                .getOrElse { host.copy(online = false, error = "Laptop identity could not be verified. Pair again.") }
                        }
                    } catch (e: CancellationException) { throw e }
                    catch (_: Exception) { group.map { it.copy(online = false, error = "Relay unavailable. Check your connection.") } }
                } }.awaitAll().flatten()
            }
            if (revision == generation) { hosts = updated; persist() }
        } finally { loading = false }
    }
}
