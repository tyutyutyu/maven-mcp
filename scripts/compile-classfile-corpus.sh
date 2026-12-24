#!/usr/bin/env bash
# Regenerates the compiled classfile corpus of tests/fixtures/classfiles/ from its sources.
# A developer runs it after changing the sources; neither CI nor the gate compiles anything.
# Needs javac and jar of JDK 25 or newer (PATH); the Kotlin set is regenerated only when
# kotlinc is on PATH, otherwise the checked-in Kotlin classes and JAR are kept.
set -euo pipefail

readonly SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly CORPUS="$(cd "${SCRIPT_DIR}/.." && pwd -P)/tests/fixtures/classfiles"
readonly SOURCES="${CORPUS}/sources"
readonly RELEASES="8 17 21 25"
# A fixed entry timestamp, so that unchanged classes give unchanged JARs.
readonly ENTRY_DATE="2026-01-01T00:00:00Z"

fail() {
  echo "compile-classfile-corpus: $*" >&2
  exit 1
}

command -v javac >/dev/null || fail "javac is not on PATH"
command -v jar >/dev/null || fail "jar is not on PATH"
javac_major="$(javac -version 2>&1 | sed -n 's/^javac \([0-9]*\).*/\1/p')"
[[ -n "${javac_major}" && "${javac_major}" -ge 25 ]] || fail "JDK 25 or newer is required"

work="$(mktemp -d)"
readonly work
trap 'rm -rf "${work}"' EXIT

# Replaces compiled/<name> and jars/corpus-<name>.jar with the classes of ${work}/<name>.
publish() {
  local name="$1"
  jar --create --file "${work}/corpus-${name}.jar" --date="${ENTRY_DATE}" -C "${work}/${name}" .
  rm -rf "${CORPUS}/compiled/${name}"
  mkdir -p "${CORPUS}/compiled" "${CORPUS}/jars"
  cp -R "${work}/${name}" "${CORPUS}/compiled/${name}"
  cp "${work}/corpus-${name}.jar" "${CORPUS}/jars/corpus-${name}.jar"
}

# Each release compiles the sources of every source level up to its own.
for release in ${RELEASES}; do
  directories=("${SOURCES}/java8")
  if ((release >= 17)); then directories+=("${SOURCES}/java17"); fi
  if ((release >= 21)); then directories+=("${SOURCES}/java21"); fi
  mapfile -t files < <(find "${directories[@]}" -name '*.java' | LC_ALL=C sort)
  javac --release "${release}" -Xlint:-options -encoding UTF-8 \
    -d "${work}/java${release}" "${files[@]}"
  publish "java${release}"
done

# Two versions of one small API, so that tests can compare them.
for version in v1 v2; do
  mapfile -t files < <(find "${SOURCES}/api-${version}" -name '*.java' | LC_ALL=C sort)
  javac --release 17 -encoding UTF-8 -d "${work}/api-${version}" "${files[@]}"
  publish "api-${version}"
done

if command -v kotlinc >/dev/null; then
  mapfile -t files < <(find "${SOURCES}/kotlin" -name '*.kt' | LC_ALL=C sort)
  kotlinc -jvm-target 1.8 -module-name corpus -d "${work}/kotlin" "${files[@]}"
  publish kotlin
else
  echo "compile-classfile-corpus: kotlinc is not on PATH; the Kotlin set is unchanged" >&2
fi
