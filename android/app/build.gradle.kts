// Module build script for the Choreographr GUI Android app.
//
// The app has no Kotlin or Java sources: Slint's android-activity backend
// embeds its input-method Java helper DEX inside the Rust cdylib and loads it
// itself (SlintAndroidJavaHelper is include_bytes!-ed by
// i-slint-backend-android-activity), which is why the manifest sets
// android:hasCode="false". Everything the app runs lives in libchoreo_gui.so,
// built by cargo-ndk into the default src/main/jniLibs directory.

plugins {
    id("com.android.application")
}

// The workspace version (root Cargo.toml, [workspace.package] version) is the
// single source of truth for the Android versionName, so the APK/AAB never
// carries a stale copy. Read the first `version = "..."` line in the manifest;
// the root package's own `version.workspace = true` does not match that shape.
val workspaceVersion: String = run {
    val line = file("../../Cargo.toml").readLines()
        .firstOrNull { it.trim().startsWith("version =") }
        ?: error("no [workspace.package] version found in ../../Cargo.toml")
    line.substringAfter("=").trim().trim('"')
}

android {
    namespace = "com.choreographr.gui"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.choreographr.gui"
        // Slint's android-activity backend documents API 26 as its minimum.
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = workspaceVersion
    }

    buildTypes {
        release {
            // No shrinking/obfuscation: the Java helper lives inside the .so
            // and is loaded reflectively by the Slint runtime, so R8 would strip
            // classes it cannot see a static reference to. Keep release identical
            // to debug apart from signing.
            isMinifyEnabled = false
        }
    }
}
