package org.corpus;

/** Constants with bodies compile to Operation$1 and Operation$2. */
public enum Operation {
    PLUS {
        @Override
        public int apply(int left, int right) {
            return left + right;
        }
    },
    MINUS {
        @Override
        public int apply(int left, int right) {
            return left - right;
        }
    };

    public abstract int apply(int left, int right);
}
