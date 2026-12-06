plugins { id("com.android.application"); id("org.jetbrains.kotlin.android"); id("org.jetbrains.kotlin.plugin.compose") }
android {
    namespace = "dev.wfy.app"
    compileSdk = 36
    ndkVersion = "28.2.13676358"
    sourceSets.getByName("main").jniLibs.srcDir(layout.buildDirectory.dir("rustJniLibs"))
    sourceSets.getByName("main").assets.srcDir(layout.buildDirectory.dir("rustNotices"))
    defaultConfig { applicationId = "dev.wfy.app"; minSdk = 26; targetSdk = 36; versionCode = 7; versionName = "0.5.0" }
    val signingKey = rootProject.file(".signing/outpost-release.jks")
    if (signingKey.exists()) signingConfigs.create("personal") {
        storeFile = signingKey
        storePassword = rootProject.file(".signing/password").readText().trim()
        keyAlias = "outpost"
        keyPassword = storePassword
    }
    buildTypes { release {
        isMinifyEnabled = true
        proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        if (signingKey.exists()) signingConfig = signingConfigs.getByName("personal")
    } }
    compileOptions { sourceCompatibility = JavaVersion.VERSION_17; targetCompatibility = JavaVersion.VERSION_17 }
    kotlinOptions { jvmTarget = "17" }
    buildFeatures { compose = true; buildConfig = true }
    packaging { resources.excludes += setOf("META-INF/DEPENDENCIES", "META-INF/LICENSE*", "META-INF/NOTICE*") }
}
val buildRustNative by tasks.registering(Exec::class) {
    workingDir(rootProject.projectDir)
    inputs.files(rootProject.fileTree("crates/outpost-native"), rootProject.fileTree("crates/outpost-core"), rootProject.file("Cargo.toml"), rootProject.file("Cargo.lock"), rootProject.file("scripts/build-native-android.ps1"), rootProject.file("scripts/build-native-android.sh"))
    outputs.dir(layout.buildDirectory.dir("rustJniLibs"))
    if (System.getProperty("os.name").startsWith("Windows")) {
        commandLine("powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "scripts/build-native-android.ps1", "-NdkDirectory", android.sdkDirectory.resolve("ndk/${android.ndkVersion}").absolutePath)
    } else {
        commandLine("sh", "scripts/build-native-android.sh", android.sdkDirectory.resolve("ndk/${android.ndkVersion}").absolutePath)
    }
}
val copyRustNotices by tasks.registering(Copy::class) {
    from(rootProject.file("docs/RUST-THIRD-PARTY-NOTICES.txt"))
    into(layout.buildDirectory.dir("rustNotices/licenses"))
}
tasks.named("preBuild") { dependsOn(buildRustNative, copyRustNotices) }
dependencies {
    testImplementation("junit:junit:4.13.2")
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")
    implementation(platform("androidx.compose:compose-bom:2025.11.01"))
    implementation("androidx.activity:activity-compose:1.11.0")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("androidx.compose.ui:ui-tooling-preview")
    debugImplementation("androidx.compose.ui:ui-tooling")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.9.4")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.9.4")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    implementation("com.github.mwiede:jsch:0.2.26")
    implementation("org.bouncycastle:bcprov-jdk18on:1.83")
}
