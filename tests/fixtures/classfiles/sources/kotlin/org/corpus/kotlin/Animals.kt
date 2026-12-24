package org.corpus.kotlin

/** One source file that compiles to several classes. */
interface Animal {
    fun sound(): String
}

class Dog : Animal {
    override fun sound(): String = "woof"
}

class Cat : Animal {
    override fun sound(): String = "meow"
}
