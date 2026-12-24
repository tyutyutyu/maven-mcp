package org.corpus;

/** Inner classes in the shape of JUnit {@code @Nested} test classes, with private access. */
public class Outer {
    private int seed = 1;

    public class Inner {
        private int step = 2;

        public class Deepest {
            public int sum() {
                return seed + step;
            }
        }
    }

    public static class StaticNested {
        public int zero() {
            return 0;
        }
    }
}
