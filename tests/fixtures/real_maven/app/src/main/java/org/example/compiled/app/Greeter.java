package org.example.compiled.app;

import org.example.compiled.core.Calculator;

/** Uses the sibling module, so `app` builds only with `core`. */
public class Greeter {
    public String greet(String name) {
        return "Hello, " + name;
    }

    public int letters(String name) {
        return new Calculator().add(name.length(), 0);
    }
}
