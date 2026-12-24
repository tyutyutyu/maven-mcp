package org.corpus;

@RuntimeTag("type")
@ClassTag
@SourceTag
public class Annotated {
    @RuntimeTag("field")
    public String name;

    @ClassTag
    @SourceTag
    public void touch() {
    }
}
