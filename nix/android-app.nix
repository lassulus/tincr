{
  lib,
  stdenv,
  gradle,
  jdk17,
  androidenv,
  tincd-android,
  # Emulator runs x86_64 while devices want aarch64.
  abi ? "arm64-v8a",
  # The unsigned release APK alone, without the tests.
  release ? false,
}:
let
  # The app has the version of the tincd inside.
  inherit ((lib.importTOML ../Cargo.toml).workspace.package) version;
  part = i: lib.toInt (lib.elemAt (lib.versions.splitVersion version) i);
  # Android only installs an update with a higher number.
  versionCode = part 0 * 1000000 + part 1 * 1000 + part 2;
  android = import ./android-env.nix { inherit lib androidenv; };
  abiTarget = {
    "arm64-v8a" = "aarch64-linux-android";
    "x86_64" = "x86_64-linux-android";
  };
  tincd = tincd-android.override { target = abiTarget.${abi}; };
in
stdenv.mkDerivation (finalAttrs: {
  pname = "tincr-app";
  inherit version;

  src = lib.fileset.toSource {
    root = ../android;
    fileset = lib.fileset.unions [
      ../android/app/src
      ../android/app/build.gradle.kts
      ../android/build.gradle.kts
      ../android/settings.gradle.kts
      ../android/gradle.properties
    ];
  };

  nativeBuildInputs = [
    gradle
    jdk17
  ];

  mitmCache = gradle.fetchDeps {
    pkg = finalAttrs.finalPackage;
    data = ./android-app-deps.json;
  };

  postPatch = ''
    mkdir -p app/src/main/jniLibs/${abi}
    cp ${tincd}/bin/tincd app/src/main/jniLibs/${abi}/libtincd.so
    cp ${tincd}/bin/tinc app/src/main/jniLibs/${abi}/libtinc.so
    cat >> gradle.properties <<EOF
    android.aapt2FromMavenOverride=${android.aapt2}
    tincr.versionCode=${toString versionCode}
    tincr.versionName=${version}
    EOF
  '';

  preBuild = ''
    export ANDROID_USER_HOME=$TMPDIR/android-user
  '';

  gradleBuildTask =
    if release then
      [ "assembleRelease" ]
    else
      [
        "assembleDebug"
        "assembleDebugAndroidTest"
      ];
  # Renders every screen state on the JVM. The PNGs go to $out/screenshots.
  doCheck = !release;
  gradleCheckTask = "recordRoborazziDebug";
  # AGP variant matching breaks the generic nixDownloadDeps task.
  gradleUpdateTask = "assembleDebug assembleDebugAndroidTest assembleRelease recordRoborazziDebug";

  env.ANDROID_HOME = android.fullSdkRoot;

  installPhase =
    if release then
      ''
        runHook preInstall
        install -Dm644 app/build/outputs/apk/release/app-release-unsigned.apk \
          $out/tincr.apk
        runHook postInstall
      ''
    else
      ''
        runHook preInstall
        install -Dm644 app/build/outputs/apk/debug/app-debug.apk \
          $out/tincr.apk
        install -Dm644 app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk \
          $out/tincr-test.apk
        cp -r app/build/outputs/roborazzi $out/screenshots
        runHook postInstall
      '';
})
