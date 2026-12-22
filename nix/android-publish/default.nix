# nixbot effect for a version tag: signs the release APK and publishes it
# for Obtainium (GitHub release) and F-Droid (repository on gh-pages).
{
  lib,
  mkEffect,
  release,
  tag,
  fdroidserver,
  apksigner,
  git,
  gh,
  jdk17_headless,
}:
assert lib.assertMsg (
  tag == "v${release.version}"
) "tag ${tag}, but Cargo.toml has version ${release.version}";
mkEffect {
  name = "android-publish";
  checkout = true;
  lock = "android-publish";
  secretsMap = {
    fdroid = "fdroid";
    git.type = "GitToken";
  };
  inputs = [
    fdroidserver
    apksigner
    git
    gh
    jdk17_headless
  ];
  env = {
    TAG = tag;
    APK = "${release}/tincr.apk";
    METADATA = "${./io.github.tincr.yml}";
    JAVA_HOME = jdk17_headless.home;
  };
  effectScript = lib.readFile ./publish.sh;
}
