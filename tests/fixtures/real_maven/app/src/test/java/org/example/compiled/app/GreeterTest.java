package org.example.compiled.app;

import static org.junit.jupiter.api.Assertions.assertEquals;

import org.junit.jupiter.api.Test;

/** `countsTheLetters` fails on purpose; the smoke asserts its report. */
class GreeterTest {
    private final Greeter greeter = new Greeter();

    @Test
    void greetsByName() {
        assertEquals("Hello, Maven", greeter.greet("Maven"));
    }

    @Test
    void countsTheLetters() {
        assertEquals(4, greeter.letters("Maven"));
    }
}
