; The installer's and uninstaller's own texts, in every language they speak.
; MUI2 has its own for the rest. UTF-8: spora.nsi includes this file as such.
;
; A string longer than 1023 characters is cut (NSIS_MAX_STRLEN), which leaves
; the uninstall question, the longest, some room but not much.
; Another language: one more MUI_LANGUAGE in spora.nsi and one more block
; here. makensis warns about a LangString a language does not have.

; ── English ──────────────────────────────────────────────────────────

LangString StrLaunch ${LANG_ENGLISH} "Launch Spora"
LangString StrSecMain ${LANG_ENGLISH} "Spora (required)"
LangString StrSecDesktop ${LANG_ENGLISH} "Desktop Shortcut"
LangString StrDescMain ${LANG_ENGLISH} "Install Spora VPN tunnel."
LangString StrDescDesktop ${LANG_ENGLISH} "Create a desktop shortcut."
LangString StrNoService ${LANG_ENGLISH} "The Spora background service could not be \
installed. A previous version may be pending removal. Please reboot and run this \
installer again."
LangString StrAskDelete ${LANG_ENGLISH} "Also delete Spora's data from this computer?$\r$\n$\r$\n\
Yes deletes, for every Windows user of this computer:$\r$\n\
- the device identity: share links you gave out stop working for good;$\r$\n\
- saved connections, relay settings and telemetry settings;$\r$\n\
- the connection logs of your shares, which record what was reached \
through them and when. You may need them to answer an abuse report about \
traffic that went through your connection;$\r$\n\
- diagnostic logs, connection records, crash reports and the app's own \
logs.$\r$\n$\r$\n\
No keeps all of it for a later reinstall. Reports you saved yourself are \
not touched."
LangString StrKept ${LANG_ENGLISH} "Kept Spora's data (%ProgramData%\Spora and each user's AppData)."
LangString StrDeleting ${LANG_ENGLISH} "Deleting Spora's data..."
LangString StrNotAllDeleted ${LANG_ENGLISH} "Could not delete all of $R0\Spora: some files are in use."

; ── Spanish ──────────────────────────────────────────────────────────

LangString StrLaunch ${LANG_SPANISH} "Abrir Spora"
LangString StrSecMain ${LANG_SPANISH} "Spora (obligatorio)"
LangString StrSecDesktop ${LANG_SPANISH} "Acceso directo en el escritorio"
LangString StrDescMain ${LANG_SPANISH} "Instala el túnel VPN de Spora."
LangString StrDescDesktop ${LANG_SPANISH} "Crea un acceso directo en el escritorio."
LangString StrNoService ${LANG_SPANISH} "No se pudo instalar el servicio en segundo plano \
de Spora. Es posible que una versión anterior esté pendiente de eliminarse. Reinicia \
el equipo y vuelve a ejecutar este instalador."
LangString StrAskDelete ${LANG_SPANISH} "¿Eliminar también los datos de Spora de este equipo?$\r$\n$\r$\n\
Con «Sí» se elimina, para todos los usuarios de Windows de este equipo:$\r$\n\
- la identidad del dispositivo: los enlaces que compartiste dejan de funcionar para siempre;$\r$\n\
- las conexiones guardadas y los ajustes de repetidores y telemetría;$\r$\n\
- los registros de conexión de tus enlaces, que indican a qué se accedió \
a través de ellos y cuándo. Puedes necesitarlos para responder a una denuncia de abuso por \
tráfico que pasó por tu conexión;$\r$\n\
- los registros de diagnóstico y de conexiones, los informes de fallos y los registros de la \
propia app.$\r$\n$\r$\n\
Con «No» se conserva todo para una reinstalación posterior. Los informes que guardaste \
no se tocan."
LangString StrKept ${LANG_SPANISH} "Se conservaron los datos de Spora (%ProgramData%\Spora y el AppData de cada usuario)."
LangString StrDeleting ${LANG_SPANISH} "Eliminando los datos de Spora..."
LangString StrNotAllDeleted ${LANG_SPANISH} "No se pudo eliminar todo el contenido de $R0\Spora: algunos archivos están en uso."

; ── Arabic ───────────────────────────────────────────────────────────

; NSIS sets a message box's Arabic to the right but reads it left to right,
; which puts dashes and full stops at the wrong end: each paragraph of one
; starts with U+202B (right-to-left embedding, over at the line break).

LangString StrLaunch ${LANG_ARABIC} "تشغيل Spora"
LangString StrSecMain ${LANG_ARABIC} "تطبيق Spora (مطلوب)"
LangString StrSecDesktop ${LANG_ARABIC} "اختصار على سطح المكتب"
LangString StrDescMain ${LANG_ARABIC} "تثبيت نفق VPN الخاص بـ Spora."
LangString StrDescDesktop ${LANG_ARABIC} "إنشاء اختصار على سطح المكتب."
LangString StrNoService ${LANG_ARABIC} "${U+202B}تعذّر تثبيت خدمة Spora التي تعمل في الخلفية. \
ربما لا يزال إصدار سابق في انتظار الإزالة. أعد تشغيل الكمبيوتر ثم شغّل هذا المثبّت مرة أخرى."
LangString StrAskDelete ${LANG_ARABIC} "${U+202B}هل تريد أيضًا حذف بيانات Spora من هذا الكمبيوتر؟$\r$\n$\r$\n\
${U+202B}يؤدي اختيار «نعم» إلى حذف ما يلي لكل مستخدمي Windows على هذا الكمبيوتر:$\r$\n\
${U+202B}- هوية الجهاز: ستتوقف روابط المشاركة التي أرسلتها عن العمل نهائيًا؛$\r$\n\
${U+202B}- الاتصالات المحفوظة وإعدادات المُرحِّلات والقياس عن بُعد؛$\r$\n\
${U+202B}- سجلات الاتصال الخاصة بمشاركاتك، وهي تسجّل ما جرى الوصول إليه عبرها ومتى. قد تحتاج \
إليها للرد على بلاغ إساءة استخدام يتعلق بحركة بيانات مرّت عبر اتصالك؛$\r$\n\
${U+202B}- سجلات التشخيص والاتصالات وتقارير الأعطال وسجلات التطبيق نفسه.$\r$\n$\r$\n\
${U+202B}يؤدي اختيار «لا» إلى الاحتفاظ بها كلها لإعادة التثبيت لاحقًا. ولن تُمَس التقارير التي حفظتها بنفسك."
LangString StrKept ${LANG_ARABIC} "تم الاحتفاظ ببيانات Spora في %ProgramData%\Spora وفي مجلد AppData لكل مستخدم."
LangString StrDeleting ${LANG_ARABIC} "جارٍ حذف بيانات Spora..."
LangString StrNotAllDeleted ${LANG_ARABIC} "تعذّر حذف كل محتويات $R0\Spora: بعض الملفات قيد الاستخدام."
