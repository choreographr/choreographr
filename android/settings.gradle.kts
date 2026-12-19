// Gradle settings for the Choreographr GUI Android project.
//
// One module only: :app (the Slint app packaged as a NativeActivity around the
// Rust cdylib cargo-ndk stages into jniLibs). The plugin and dependency
// repositories are centralised here so the module build script stays
// declarative.

pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "choreographr-gui"
include(":app")
