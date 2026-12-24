package org.corpus.api;

import java.io.IOException;

/**
 * Version 2 makes {@code name} final, widens the {@code throws} clause of {@code load} and makes
 * {@code Options} public, which only its {@code InnerClasses} entry records.
 */
public class Service {
    public String name() {
        return "service";
    }

    public void load() throws IOException {
    }

    public static class Builder {
    }

    protected static class Options {
    }

    static class Internal {
    }

    private static class Secret {
    }
}
