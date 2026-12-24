package org.corpus;

/** Record pattern and type switch: invokedynamic with the SwitchBootstraps bootstrap. */
public class ShapeDescriber {
    public String describe(Shape shape) {
        return switch (shape) {
            case Circle(double radius) -> "circle " + radius;
            case Square square -> "square";
        };
    }
}
