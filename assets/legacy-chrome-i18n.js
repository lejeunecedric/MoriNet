// Localize MoriNet controls in books containing an older generated morinet.js.
(function () {
    var meta = document.querySelector('meta[name="morinet-ui-language"]');
    var lang = meta ? meta.getAttribute('content') : 'en';
    var labels = {
        en: ['Zoom out', 'Zoom in', 'Reset zoom', 'Close this vault (back to My vaults)', 'Close this vault', 'Close vault', 'Looks'],
        fr: ['Réduire le zoom', 'Agrandir le zoom', 'Réinitialiser le zoom', 'Fermer ce coffre (retour à mes coffres)', 'Fermer ce coffre', 'Fermer le coffre', 'Apparence'],
        es: ['Reducir zoom', 'Ampliar zoom', 'Restablecer zoom', 'Cerrar esta bóveda (volver a mis bóvedas)', 'Cerrar esta bóveda', 'Cerrar bóveda', 'Aspecto'],
        de: ['Verkleinern', 'Vergrößern', 'Zoom zurücksetzen', 'Diesen Tresor schließen (zurück zu meinen Tresoren)', 'Diesen Tresor schließen', 'Tresor schließen', 'Aussehen']
    };
    var text = Object.prototype.hasOwnProperty.call(labels, lang) ? labels[lang] : labels.en;
    function updateControl(node, title) {
        if (!node) return;
        node.title = title;
        node.setAttribute('aria-label', title);
    }
    function translate() {
        var bar = document.getElementById('km-zoom-bar');
        if (bar) {
            updateControl(bar.querySelector('button[title="Zoom out"]'), text[0]);
            updateControl(bar.querySelector('button[title="Zoom in"]'), text[1]);
        }
        updateControl(document.getElementById('km-zoom-reset'), text[2]);
        var close = document.getElementById('morinet-close-vault');
        if (close) {
            close.title = text[3];
            close.setAttribute('aria-label', text[4]);
            close.textContent = '✕ ' + text[5];
        }
        var item = document.getElementById('morinet-looks-light');
        var heading = item && item.parentNode && item.parentNode.previousElementSibling;
        if (heading && heading.textContent.trim() === 'Looks') heading.textContent = text[6];
    }
    function schedule() { window.setTimeout(translate, 0); }
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', schedule, { once: true });
    else schedule();
})();
