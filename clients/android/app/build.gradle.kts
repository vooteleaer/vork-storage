plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
    alias(libs.plugins.kotlin.compose)
}

// The version (docs/storage/versioning.md): the workspace's, a release's when
// this commit is tagged with it, else a build towards it; the commit count is
// the versionCode, so each build installs over the one before. 1000 is added:
// storage was built in vØrk's repository until 2026-11-27, whose count (up
// to 210) its installs already have.
// clients/android/ in the vork-storage repository.
val repo = rootProject.projectDir.parentFile.parentFile
fun git(vararg args: String): String = try {
    ProcessBuilder(listOf("git", "-C", repo.path) + args).redirectErrorStream(true).start().inputStream.bufferedReader().readText().trim()
} catch (e: Exception) {
    ""
}
// The release's version: the workspace's ([workspace.package]).
val workspaceVersion = File(repo, "Cargo.toml").readLines().dropWhile { it.trim() != "[workspace.package]" }.first { it.startsWith("version = ") }.substringAfter('"').substringBefore('"')
val commits = git("rev-list", "--count", "HEAD").toIntOrNull() ?: 1
val released = git("describe", "--exact-match", "--tags", "HEAD") == "v$workspaceVersion"

android {
    namespace = "org.vork.desktop"
    compileSdk = 34

    defaultConfig {
        applicationId = "org.vork.storage"
        minSdk = 26
        targetSdk = 34
        versionCode = 1000 + commits
        versionName = if (released) workspaceVersion else "$workspaceVersion-dev.$commits"
        // Only the ABIs build-apk.ps1 built (its jniLibs), so a device of
        // another one isn't offered an APK without the app's own libraries.
        ndk { abiFilters += (File(projectDir, "src/main/jniLibs").listFiles()?.filter { it.isDirectory }?.map { it.name } ?: emptyList()).ifEmpty { listOf("arm64-v8a") } }
    }

    buildFeatures { compose = true }

    buildTypes {
        // Shrunk (R8 keeps the native methods the JNI library implements).
        // Signed with the debug key for now: for testers, not a store.
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    // vorkd runs as a program from the native library folder (Android
    // lets an app execute its native libraries, not files it writes): it
    // must be extracted there, not left in the APK.
    packaging { jniLibs { useLegacyPackaging = true } }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }
}

dependencies {
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.material3)
    implementation(libs.androidx.compose.material.icons)
}
