package org.corpus.api;

/** Version 1 permits one subtype less. */
public sealed interface Shape permits Circle, Square, Triangle {
}
