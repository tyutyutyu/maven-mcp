module org.corpus {
    exports org.corpus;

    uses org.corpus.Greeter;

    provides org.corpus.Greeter with org.corpus.EnglishGreeter;
}
