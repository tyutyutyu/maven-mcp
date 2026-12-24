package org.example.compiled.core;

import org.jspecify.annotations.Nullable;

/** Covered completely by CalculatorTest. */
public class Calculator {
    public int add(int left, int right) {
        return left + right;
    }

    public String sign(int value) {
        if (value < 0) {
            return "negative";
        }
        return value == 0 ? "zero" : "positive";
    }

    public int parse(@Nullable String text) {
        return text == null ? 0 : Integer.parseInt(text);
    }
}
