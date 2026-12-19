// Root build script for the Choreographr GUI Android project.
//
// Android Gradle Plugin 9.5.3 — the newest stable release in Google's Maven
// repository (the 9.6.0 and 9.7.0 metadata entries are prereleases). AGP 9.5
// requires Gradle 9.6.0 or newer (its compatibility table), JDK 17 or newer,
// and SDK Build Tools 36.0.0. The build is driven by a system `gradle`
// (`just gui-android`), so no wrapper JAR is committed here.
//
// The plugin is declared with `apply false` at the root and applied by the
// single :app module, which keeps the whole project's AGP version in one
// place.
plugins {
    id("com.android.application") version "9.5.3" apply false
}
