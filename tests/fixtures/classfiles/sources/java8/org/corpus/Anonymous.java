package org.corpus;

/** The returned task compiles to Anonymous$1. */
public class Anonymous {
    private int count;

    public Runnable task() {
        return new Runnable() {
            @Override
            public void run() {
                count++;
            }
        };
    }
}
