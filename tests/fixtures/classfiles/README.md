# Compiled classfile corpus

Real compiler output that the unit and STDIO tests index, so that a construct the
classfile parser cannot read fails a test instead of dropping out of hierarchy
and reference search. The tests only read the checked-in files; neither CI nor
the gate compiles anything.

| Path | Content |
| --- | --- |
| `sources/java8/` | enum with constant bodies, inner and nested classes, anonymous class, lambdas, generics, annotations with each retention |
| `sources/java17/` | adds records, a sealed interface with its permitted classes, and `module-info` |
| `sources/java21/` | adds a record pattern in a type switch |
| `sources/kotlin/` | several classes in one file, a file facade, a data class |
| `sources/api-v1/`, `sources/api-v2/` | two versions of one API: records, a sealed interface, nested classes of every visibility, and modifier, `permits` and `throws` changes |
| `compiled/<set>/` | the class files of each set: `java8`, `java17`, `java21`, `java25`, `kotlin`, `api-v1`, `api-v2` |
| `jars/corpus-<set>.jar` | the same class files packaged as one JAR per set |

In the JARs of the modular sets (`java17`, `java21` and `java25`),
`module-info.class` differs from the copy in `compiled/`: `jar` adds a
`ModulePackages` attribute to it.

`java8`, `java17`, `java21` and `java25` are compiled with `javac --release` from
the sources of every source level up to their own. `api-v1` and `api-v2` are each
compiled with `--release 17` from their own sources.

## Regenerating

Run this from the repository root after changing a source file, then commit the
sources, `compiled/` and `jars/` together:

```bash
scripts/compile-classfile-corpus.sh
```

It needs `javac` and `jar` of JDK 25 or newer on `PATH`. The Kotlin set is
rebuilt only when `kotlinc` is also on `PATH`; otherwise the checked-in Kotlin
files stay unchanged. The checked-in files come from Temurin JDK 25.0.5 and
Kotlin 2.5.0. Keep the corpus small, and update the expected class lists in
`tests/mcp_class_tools.rs` and `tests/unit/index/corpus.rs` when the set of classes
changes.
