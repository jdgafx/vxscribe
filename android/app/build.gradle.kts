plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.vxscribe.android"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.vxscribe.android"
        minSdk = 29
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
    }

    // Keystore is mounted at build time and never committed; with no keystore the release
    // build fails at signing validation instead of producing an uninstallable unsigned APK.
    signingConfigs {
        create("release") {
            System.getenv("VX_KEYSTORE_PATH")?.let { path ->
                storeFile = file(path)
                storePassword = System.getenv("VX_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("VX_KEY_ALIAS") ?: "vxscribe"
                keyPassword = System.getenv("VX_KEY_PASSWORD") ?: System.getenv("VX_KEYSTORE_PASSWORD")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = signingConfigs.getByName("release")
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
    implementation("androidx.security:security-crypto:1.1.0-alpha06")
    implementation("androidx.work:work-runtime:2.9.1")
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    testImplementation("junit:junit:4.13.2")
}
