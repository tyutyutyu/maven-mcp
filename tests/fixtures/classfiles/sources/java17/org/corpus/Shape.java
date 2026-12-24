package org.corpus;

/** A sealed interface: PermittedSubclasses attribute. */
public sealed interface Shape permits Circle, Square {
}
