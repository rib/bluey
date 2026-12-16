# Publishing Bluey's Android library to Maven Central

Bluey's Rust Android backend needs the Java classes in
`io.github.bluey-project:bluey`. The Android archive (AAR) contains the Java
bridge and [consumer rules](consumer-rules.pro) for R8. Applications package
the Rust native library separately.

Publish snapshots locally. For release candidates and final releases,
[push a release tag](#publish-from-github-actions) to have GitHub Actions
build, sign and upload the AAR. A maintainer then approves publication
in the Central Portal.

## Choose a version

[build.gradle](build.gradle) sets `baseVersion` independently of Cargo. Update
it there when bumping the version. Gradle appends `versionSuffix` at build time.

| Build | Example version | Git tag | Local Gradle options |
| --- | --- | --- | --- |
| Snapshot | `0.1.0-SNAPSHOT` | None | Default |
| Release candidate | `0.1.0-RC1` | `android-v0.1.0-RC1` | `-PversionSuffix=-RC1` |
| Final release | `0.1.0` | `android-v0.1.0` | `-PversionSuffix= -PallowFullRelease=true` |

An empty suffix requires the explicit release flag even for local builds.
Keep the flag on the command line so the safeguard stays in place for future
builds. Published RCs and final releases are immutable. Use `-RC2` for a
second candidate or bump `baseVersion` for a new final release.

## Build and test locally

Set `JAVA_HOME` to a JDK such as JDK 17 or 21 and `ANDROID_HOME` to an
Android SDK with Platform 36 and Build Tools 36.0.0 installed. Gradle resolves
`io.github.jni-rs:jbindgen-annotations:0.1.0-RC1` at compile time only.

If the Java bridge changed, verify that the checked-in [JNI bindings](../android/bindings.rs)
match the Java sources. Follow the [JNI setup instructions](../../README.md#android-jni-bindings)
for jbindgen and rustfmt, then run the check from the repository root.

```sh
bluey/src/android/generate-bindings.sh --check
```

Start at the repository root and stay in the Java project for all Gradle commands.

```sh
cd bluey/src/java
./gradlew clean assembleRelease generatePomFileForMavenPublication
unzip -l build/outputs/aar/bluey-release.aar
cat build/publications/maven/pom-default.xml
```

Check that the AAR contains `classes.jar` and `proguard.txt`. Review the POM
coordinates, `aar` packaging and SCM links before uploading. Check that the
POM lists both license options, [MIT](../../../LICENSE-MIT) and
[Apache 2.0](../../../LICENSE-APACHE).

Test a snapshot without Central credentials using Maven Local. Gradle skips
signing snapshots when no signing key is configured. If you've already set
`signing.gnupg.executable`, Gradle will try to sign even a local snapshot
and GPG needs access to your secret key.

```sh
./gradlew publishToMavenLocal
repo="$HOME/.m2/repository/io/github/bluey-project/bluey"
ls "$repo/0.1.0-SNAPSHOT/"
```

Expect an AAR, POM, Gradle module metadata, sources JAR and Javadoc JAR.
Adjust the example versions throughout this guide if you changed `baseVersion`.

## Set up Central access and signing

1. [Create a Central Portal account](https://central.sonatype.org/register/central-portal/)
   and ask a maintainer for publishing access to the
   [`io.github.bluey-project` namespace](https://central.sonatype.com/publishing/namespaces).
   For snapshots, check that [snapshots are enabled](https://central.sonatype.org/publish/publish-portal-snapshots/)
   on that namespace.
2. Reuse your local Central token if it has access to Bluey's namespace.
   Otherwise, [generate a Portal user token](https://central.sonatype.org/publish/generate-portal-token/).
3. For RCs and final releases, use a GPG signing key and
   [publish its public key](https://central.sonatype.org/publish/requirements/gpg/)
   so Central can verify the signatures. Signing is optional for snapshots.

```sh
gpg --full-generate-key  # Only if you need a new key
gpg --list-secret-keys --keyid-format=long
gpg --keyserver keyserver.ubuntu.com --send-keys YOUR_KEY_FINGERPRINT
```

### Choose credentials

For local publishing, Bluey and jbindgen share one token with access to
`io.github.bluey-project` and `io.github.jni-rs`. Set the token's username and
password once in `~/.gradle/gradle.properties`. Keep credentials out of the
checkout.

```properties
mavenCentralUsername=your-token-username
mavenCentralPassword=your-token-password
```

### GitHub Actions credentials

The [publishing workflow](../../../.github/workflows/publish-android.yml)
uses the `maven-central` GitHub environment. In **Settings → Environments**,
restrict deployments to tags matching `android-v*`. Keep the repository's
tag ruleset in place so only release maintainers can create these tags.

Use a dedicated Central token and a passphrase-protected CI signing key.
Configure these secrets on the environment so only jobs using it can access
them. If moving existing secrets, remove the repository copies after setup.

| GitHub secret | Value |
| --- | --- |
| `CENTRAL_USERNAME` | Username from the CI token |
| `CENTRAL_TOKEN` | Password from the same token |
| `MAVEN_GPG_PRIVATE_KEY` | ASCII-armored private key, including the header, footer and line breaks |
| `MAVEN_GPG_PASSPHRASE` | Passphrase for the CI key |

#### Generate and export the CI signing key

On a trusted machine, generate a dedicated RSA signing key. Choose a strong,
unique passphrase when GnuPG prompts you and save it in a password manager.
This example key expires in two years. Set a reminder to renew or replace it
before then.

```sh
uid='Bluey Android CI <41898282+github-actions[bot]@users.noreply.github.com>'
gpg --quick-generate-key "$uid" rsa4096 sign 2y
gpg --list-secret-keys --fingerprint "$uid"
```

Copy the full fingerprint below the new `sec` line. Replace the placeholder
with that fingerprint and publish the **public key** so Central can verify
signatures.

```sh
fingerprint=YOUR_CI_KEY_FINGERPRINT
gpg --keyserver keyserver.ubuntu.com --send-keys "$fingerprint"
```

In the same terminal, use the authenticated [GitHub CLI](https://cli.github.com/manual/gh_secret_set)
to export the **private key** directly into the environment secret. The first
command pipes the complete ASCII-armored block to GitHub without writing a
key file. The [Gradle plugin](https://vanniktech.github.io/gradle-maven-publish-plugin/central/#secrets)
reads this format directly, so skip any extra Base64 encoding.

```sh
gpg --armor --export-secret-keys "${fingerprint:?Set the CI key fingerprint}" |
  gh secret set MAVEN_GPG_PRIVATE_KEY --repo bluey-project/bluey --env maven-central

gh secret set MAVEN_GPG_PASSPHRASE --repo bluey-project/bluey --env maven-central
```

Enter the same passphrase at the second command's prompt. Keep the private
key and its revocation certificate backed up securely.

### Test signing locally

To have GnuPG prompt for the passphrase through its agent, add this setting
to `~/.gradle/gradle.properties`. Omit it for unsigned snapshots.

```properties
signing.gnupg.executable=gpg
```

Restrict access to the file and rehearse signing a candidate locally.

```sh
chmod 600 ~/.gradle/gradle.properties
./gradlew signMavenPublication publishToMavenLocal -PversionSuffix=-RC1
version=0.1.0-RC1
artifact="$HOME/.m2/repository/io/github/bluey-project/bluey/$version/bluey-$version"
for suffix in .aar .pom .module -sources.jar -javadoc.jar; do
    gpg --verify "$artifact$suffix.asc" "$artifact$suffix" || break
done
```

Check that each artifact has a matching `.asc` file and that GPG reports a
good signature from the expected key.

## Publish a snapshot

```sh
./gradlew publishToMavenCentral
curl -fsSL https://central.sonatype.com/repository/maven-snapshots/io/github/bluey-project/bluey/0.1.0-SNAPSHOT/maven-metadata.xml
```

Check the timestamp in the metadata. Snapshot consumers need the
[`maven-snapshots` repository](https://central.sonatype.org/publish/publish-portal-snapshots/#consuming-snapshot-releases-for-your-project)
in their Gradle settings.

## Publish from GitHub Actions

1. Check that the reviewed commit includes the workflow and the intended
   `baseVersion` in `bluey/src/java/build.gradle`. Leave the RC suffix out
   of `baseVersion`.
2. From the repository root, tag that commit. This example uses the tip of
   `origin/main`. For the final release, set `tag=android-v0.1.0` instead.

   ```sh
   git fetch origin
   tag=android-v0.1.0-RC1
   git tag -a "$tag" origin/main -m "Release $tag"
   git push origin "refs/tags/$tag"
   ```

3. Check **Actions → Publish Bluey Android to Maven Central**. The workflow
   accepts `android-vX.Y.Z` and `android-vX.Y.Z-RC<N>` with RC numbers
   starting at 1. It rejects malformed suffixes such as `-rc1` and `-RC`.
   **Omitting the suffix entirely selects a final release.** The workflow
   compares the generated POM version with the full tag before signing and
   uploading. Moving or deleting a tag doesn't trigger another upload.
4. [Complete publication in the Central Portal](#complete-publication-in-the-central-portal).
   If a run failed, check for an existing deployment before retrying. For a
   transient failure, rerun the failed job on the same tag.

## Publish an RC or final release locally

Use a clean checkout of the reviewed commit. Run **one** of the following
commands for the version you intend to upload.

### Release candidate

```sh
./gradlew publishToMavenCentral -PversionSuffix=-RC1
```

### Final release

```sh
./gradlew publishToMavenCentral -PversionSuffix= -PallowFullRelease=true
```

## Complete publication in the Central Portal

1. Open [Deployments](https://central.sonatype.com/publishing/deployments).
   The [Gradle plugin](https://vanniktech.github.io/gradle-maven-publish-plugin/central/#publishing-releases)
   leaves the final publication step to you. Wait for validation and check
   the full version, including the RC suffix if applicable. If the version
   is wrong, drop the deployment. If validation fails, inspect the errors,
   drop the failed deployment, fix the problem and upload again.
2. Click **Publish** and wait for **Published**. Once Central has synced,
   verify that the AAR and POM are available for the version you published.

   ```sh
   version=0.1.0-RC1  # Use 0.1.0 for the final release
   url="https://repo.maven.apache.org/maven2/io/github/bluey-project/bluey/$version"
   curl -fsSI "$url/bluey-$version.aar"
   curl -fsSI "$url/bluey-$version.pom"
   ```

3. Test the published version in an Android app using `mavenCentral()` and the
   matching Rust backend. For example, add the following to the app's Gradle
   dependencies for RC1.

   ```groovy
   implementation 'io.github.bluey-project:bluey:0.1.0-RC1'
   ```

   Use the AAR as the app's only copy of the bridge classes.
   [Bluey UI](../../../bluey-ui/app/build.gradle) compiles the Java sources
   directly, so its normal build doesn't test the published AAR.
