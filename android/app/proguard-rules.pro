# Media3, Compose and AndroidX ship their own consumer R8 rules.

# NewPipeExtractor runs YouTube's player JavaScript through Rhino, which is reflection-heavy.
# Same rules as the NewPipe app.
-keep class org.mozilla.javascript.** { *; }
-keep class org.mozilla.classfile.ClassFileWriter
-dontwarn org.mozilla.javascript.tools.**
# Rhino references desktop-JVM APIs that Android doesn't have and NewPipe never calls.
-dontwarn java.beans.**
-dontwarn javax.script.**
-dontwarn jdk.dynalink.**
# Relative upload dates ("3 days ago") are parsed with patterns loaded by name.
-keep class org.schabi.newpipe.extractor.timeago.patterns.** { *; }
