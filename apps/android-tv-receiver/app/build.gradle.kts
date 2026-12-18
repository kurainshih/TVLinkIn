import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

// Rust workspace 根目錄（apps/android-tv-receiver/app → repo 根）。
val rustRoot = rootProject.projectDir.resolve("../..").canonicalFile
val rustJniDir = layout.buildDirectory.dir("rustJniLibs")
val uniffiOutDir = layout.buildDirectory.dir("generated/uniffi")

android {
    namespace = "com.tvlinkin.tv"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.tvlinkin.tv"
        minSdk = 28 // 規格書 4.4：Android TV 9.0 以上
        targetSdk = 35
        versionCode = 2
        versionName = "0.2.0"
        ndk {
            // 規格書 6：只打包必要 ABI
            abiFilters += listOf("arm64-v8a", "armeabi-v7a")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
    buildFeatures {
        compose = true
    }
    sourceSets["main"].apply {
        jniLibs.srcDir(rustJniDir)
        java.srcDir(uniffiOutDir)
    }
}

/**
 * 以 cargo-ndk 交叉編譯 cast-ffi（需要先 `cargo install cargo-ndk` 並安裝 Android NDK），
 * 再用 uniffi-bindgen 產生 Kotlin 綁定。
 */
val buildRust by tasks.registering(Exec::class) {
    workingDir = rustRoot
    commandLine(
        "cargo", "ndk",
        "-t", "arm64-v8a", "-t", "armeabi-v7a",
        "--platform", "28",
        "-o", rustJniDir.get().asFile.absolutePath,
        "build", "--release", "-p", "cast-ffi",
    )
}

// release 版 .so 會被 strip，UniFFI 的中繼資料也跟著消失，所以綁定改從主機的 debug 版產生
// （綁定與 CPU 架構無關）。
val hostLibName = System.getProperty("os.name").lowercase().let { os ->
    when {
        os.contains("win") -> "cast_ffi.dll"
        os.contains("mac") -> "libcast_ffi.dylib"
        else -> "libcast_ffi.so"
    }
}

val buildHostFfi by tasks.registering(Exec::class) {
    workingDir = rustRoot
    commandLine("cargo", "build", "-p", "cast-ffi")
}

val generateUniffiBindings by tasks.registering(Exec::class) {
    dependsOn(buildHostFfi)
    workingDir = rustRoot
    commandLine(
        "cargo", "run", "-p", "cast-ffi", "--features", "bindgen", "--bin", "uniffi-bindgen", "--",
        "generate",
        "--library", rustRoot.resolve("target/debug/$hostLibName").absolutePath,
        "--language", "kotlin",
        "--no-format",
        "--out-dir", uniffiOutDir.get().asFile.absolutePath,
    )
}

tasks.named("preBuild") { dependsOn(buildRust, generateUniffiBindings) }

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2024.12.01")
    implementation(composeBom)
    implementation("androidx.activity:activity-compose:1.9.3")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.tv:tv-material:1.0.0")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.8.7")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.8.7")

    implementation("androidx.media3:media3-exoplayer:1.5.1")
    implementation("androidx.media3:media3-ui:1.5.1")

    // UniFFI 產生的 Kotlin 綁定透過 JNA 呼叫 Rust。
    implementation("net.java.dev.jna:jna:5.15.0@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.9.0")
}
