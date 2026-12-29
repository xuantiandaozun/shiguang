-keepattributes *Annotation*, InnerClasses
-dontnote kotlinx.serialization.AnnotationsKt
-keepclassmembers class kotlinx.serialization.json.** {
    *** Companion;
}
-keepclasseswithmembers class kotlinx.serialization.json.** {
    kotlinx.serialization.KSerializer serializer(...);
}
-keep,includedescriptorclasses class com.shiguang.mobile.data.model.**$$serializer { *; }
-keepclassmembers class com.shiguang.mobile.data.model.** {
    *** Companion;
}
-keepclasseswithmembers class com.shiguang.mobile.data.model.** {
    kotlinx.serialization.KSerializer serializer(...);
}
