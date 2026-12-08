// Applies the remembered theme before the first paint. Absent attribute means "follow the system".
(function () {
  try {
    var t = localStorage.getItem('poolgate.theme');
    if (t === 'light' || t === 'dark') document.documentElement.setAttribute('data-theme', t);
  } catch (e) {
    // Storage unavailable: the system theme applies.
  }
})();
