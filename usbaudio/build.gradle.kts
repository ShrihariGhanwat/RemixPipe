/*
 * SPDX-License-Identifier: GPL-3.0-or-later
 *
 * Vendored from https://github.com/johnneerdael/usbdac (GPL-3.0-only), commit f80af27.
 * Kotlin API in src/main/kotlin, Rust core in rust/, built with cargo-ndk.
 */

import org.jetbrains.kotlin.gradle.dsl.JvmTarget
import javax.inject.Inject

plugins {
    alias(libs.plugins.android.library.classic)
}

val ndkVersionPin = "28.2.13676358"

// Only arm64-v8a is built (Poco F4). Override with -Pusbdac.abis=arm64-v8a,x86_64 if needed.
val targetAbis = providers.gradleProperty("usbdac.abis")
    .map { list -> list.split(',').map { it.trim() }.filter { it.isNotEmpty() } }
    .orElse(listOf("arm64-v8a"))

// -Pusbdac.skipNative=true skips cargo (Kotlin-only checks); the resulting APK has no libusbdac.so.
val skipNative = providers.gradleProperty("usbdac.skipNative").map { it.toBoolean() }.orElse(false)

android {
    namespace = "dev.usbdac"
    compileSdk {
        version = release(NEWPIPE_VERSION_SDK_COMPILE_MAJOR) {
            minorApiLevel = NEWPIPE_VERSION_SDK_COMPILE_MINOR
        }
    }
    ndkVersion = ndkVersionPin

    defaultConfig {
        minSdk {
            version = release(NEWPIPE_VERSION_SDK_MIN)
        }
        // R8 must keep the JNI surface of libusbdac.so
        consumerProguardFiles("consumer-rules.pro")
        ndk {
            abiFilters += targetAbis.get()
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

kotlin {
    explicitApi()
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
    }
}

dependencies {
    compileOnly("androidx.annotation:annotation:1.9.1")
    api(libs.jetbrains.coroutines.core)
}

abstract class BuildUsbdacNative @Inject constructor(private val execOps: ExecOperations) : DefaultTask() {
    @get:Input abstract val abis: ListProperty<String>
    @get:Input abstract val ndkVersion: Property<String>
    @get:Input abstract val skip: Property<Boolean>
    @get:InputFiles
    @get:PathSensitive(PathSensitivity.RELATIVE)
    abstract val rustSources: ConfigurableFileCollection
    @get:Internal abstract val rustDir: DirectoryProperty
    @get:Internal abstract val ndkDir: DirectoryProperty
    @get:OutputDirectory abstract val jniLibsDir: DirectoryProperty

    @TaskAction
    fun build() {
        if (skip.get()) return
        val out = jniLibsDir.get().asFile
        out.deleteRecursively()
        val cargoBin = "${System.getProperty("user.home")}/.cargo/bin"
        val arguments = mutableListOf("cargo", "ndk")
        abis.get().forEach { arguments += listOf("-t", it) }
        arguments += listOf("-o", out.absolutePath, "build", "-p", "usbdac-jni", "--release")
        execOps.exec {
            workingDir = rustDir.get().asFile
            environment("PATH", cargoBin + File.pathSeparator + System.getenv("PATH").orEmpty())
            environment("ANDROID_NDK_HOME", ndkDir.get().asFile.absolutePath)
            commandLine(arguments)
        }
    }
}

val buildUsbdacNative by tasks.registering(BuildUsbdacNative::class) {
    group = "build"
    description = "Builds libusbdac.so with cargo-ndk."
    abis.set(targetAbis)
    ndkVersion.set(ndkVersionPin)
    skip.set(skipNative)
    rustDir.set(layout.projectDirectory.dir("rust"))
    ndkDir.set(androidComponents.sdkComponents.ndkDirectory)
    jniLibsDir.set(layout.projectDirectory.dir("src/main/jniLibs"))
    rustSources.from(
        fileTree(layout.projectDirectory.dir("rust")) {
            include("Cargo.toml", "Cargo.lock", "crates/**/Cargo.toml", "crates/**/*.rs", "crates/**/assets/**")
        }
    )
}
tasks.named("preBuild") { dependsOn(buildUsbdacNative) }
