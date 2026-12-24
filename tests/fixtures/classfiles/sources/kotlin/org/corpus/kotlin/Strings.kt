package org.corpus.kotlin

/** Top-level functions compile to the file facade StringsKt. */
fun shout(value: String): String = value.uppercase()

fun whisper(value: String): String = value.lowercase()
