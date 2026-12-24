package org.corpus;

import java.util.function.Function;

/** Generic type and members: Signature attributes. */
public class Box<T extends Comparable<T>> implements Comparable<Box<T>> {
    private final T value;

    public Box(T value) {
        this.value = value;
    }

    public <R> R map(Function<? super T, ? extends R> mapper) {
        return mapper.apply(value);
    }

    @Override
    public int compareTo(Box<T> other) {
        return value.compareTo(other.value);
    }
}
