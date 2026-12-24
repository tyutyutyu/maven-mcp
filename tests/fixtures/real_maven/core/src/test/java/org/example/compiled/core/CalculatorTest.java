package org.example.compiled.core;

import static org.junit.jupiter.api.Assertions.assertEquals;

import org.junit.jupiter.api.Nested;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.CsvSource;

/** Five passing tests: one plain, three parameterized and one nested. */
class CalculatorTest {
    private final Calculator calculator = new Calculator();

    @Test
    void addsTwoNumbers() {
        assertEquals(5, calculator.add(2, 3));
    }

    @ParameterizedTest
    @CsvSource({"-4, negative", "0, zero", "7, positive"})
    void namesTheSign(int value, String expected) {
        assertEquals(expected, calculator.sign(value));
    }

    @Nested
    class Parsing {
        @Test
        void readsAnAbsentValueAsZero() {
            assertEquals(0, calculator.parse(null));
        }
    }
}
