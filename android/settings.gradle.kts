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
        // NewPipeExtractor (SoundCloud search + streams) is only published on JitPack.
        maven("https://jitpack.io")
    }
}
rootProject.name = "FlyPlayer"
include(":app")
