package org.corpus;

import java.util.function.Function;

/** Lambdas and method references: invokedynamic with a BootstrapMethods attribute. */
public class Lambdas {
    public Function<String, Integer> length() {
        return String::length;
    }

    public Runnable printer(String message) {
        return () -> System.out.println(message);
    }
}
