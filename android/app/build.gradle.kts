plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.uulite.remote"
    compileSdk = 34

    buildFeatures { buildConfig = true }

    defaultConfig {
        applicationId = "com.uulite.remote"
        minSdk = 26
        targetSdk = 34
        val appVer = (project.findProperty("appVersion") as String?)?.trim().takeUnless { it.isNullOrEmpty() } ?: "3.9.30"
        val verParts = appVer.split('.').map { it.toInt() }
        require(verParts.size == 3 && verParts[0] in 1..209999 && verParts.drop(1).all { it in 0..99 }) {
            "Expected major.minor.patch with minor and patch in 0..99"
        }
        versionCode = verParts[0] * 10000 + verParts[1] * 100 + verParts[2]
        versionName = appVer

        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    packaging {
        jniLibs {
            useLegacyPackaging = true
            keepDebugSymbols += setOf("**/libeasytier_core.so", "**/libeasytier_cli.so")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            // Sign the unsigned APK in a separate step, outside Gradle.
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }
}

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")
    implementation("androidx.appcompat:appcompat:1.7.0")
    implementation("com.google.android.material:material:1.12.0")
}
