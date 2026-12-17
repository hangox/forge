defineBlitz({
  data({ initialData }) {
    return {
      headerType: 4,
      headerTitle: 'Forge 严重告警',
      summary: '',
      hasRunner: false,
      runnerTitle: '',
      runnerSub: '',
      hasFields: false,
      fields: [],
      hasLink: false,
      linkLabel: '查看 Runner 详情 ↗',
      linkUrl: '',
      hasManageLink: false,
      manageLabel: '管理订阅',
      manageUrl: '',
      footerMeta: '',
      ...(initialData || {}),
    };
  },
  openExternal(targetUrl) {
    if (!targetUrl) {
      return;
    }
    if (typeof pp !== 'undefined' && typeof pp.openSysBrowser === 'function') {
      pp.openSysBrowser({ url: targetUrl }).catch(function (err) {
        console.error('openSysBrowser failed:', err);
      });
      return;
    }
    if (typeof pp !== 'undefined' && typeof pp.startWebView === 'function') {
      pp.startWebView({ url: targetUrl }).catch(function (err) {
        console.error('startWebView fallback failed:', err);
      });
    }
  },
  openDetail() {
    this.openExternal(this.data.linkUrl);
  },
  openManage() {
    this.openExternal(this.data.manageUrl);
  },
});
