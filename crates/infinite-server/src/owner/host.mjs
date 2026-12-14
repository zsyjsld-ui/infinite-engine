// The node id, revision and world generation are checked a second time
// by the destination, even across a management handoff or a reordered list.
export function hostButtons(node,i) {
  const s=node?.setup, live=node?.live;
  if(!s?.revision || !s.epoch || (live && live.epoch!==s.epoch)) return '';
  const button=(action,text)=>'<button class="btn compact" type="button" data-host="'+action+'" data-index="'+i+'">'+text+'</button>';
  switch(s.phase) {
    case 'parked':return button('join','重新加入');
    case 'retry':return button('retry','重试安全退出');
    case 'running':
      if(!live) return s.epoch==='0' && !node.stopped ? button('leave','退出接管') : '';
      return live.maintenance ? button('cancel','恢复接入')+button('leave','保存并退出') : button('maintain','开始维护');
    default:return '';
  }
}

export function hostAction(nodes,i,action) {
  const n=nodes[i], s=n.setup;
  const peers=nodes.filter(p=>p && p.id!==n.id && p.setup?.group===s.group && p.setup.phase==='running' && !p.stopped);
  const handoff=peers.length?'另有 '+peers.length+' 台运行中的宿主。接管需要存档多数派，玩家需要重连。':
    '当前看不到其他运行中的宿主。退出后整个区可能停服，直到重新加入。';
  const storage=s.extra?'退出后可在原配对发起节点移除本机。':'本机仍提供存档副本，请保持进程在线。';
  const messages={
    maintain:['开始维护？','暂停新登录和重连，已在线的 '+n.live?.players+' 名玩家可以继续游戏。','请通知玩家。可随时恢复接入，点击「保存并退出」才会断开连接。'],
    cancel:['结束维护？','恢复登录和重连，自动负载保护继续生效。'],
    join:['重新加入服务器组？','将检查副本、游戏端口和已保存的配置。若组内暂无主用，本机可能立即接管。'],
    retry:['重试安全退出？','请先恢复磁盘和副本连接。未确认前请勿关机。',storage],
    leave:n.live?['保存并退出主用服务？','将断开 '+n.live.players+' 名玩家并等待存档确认。',handoff,storage]:
      ['退出接管？','本机不再自动接管，重启后仍保持退出。',storage]
  };
  const [title,...lines]=messages[action];
  return {title,lines,payload:['host',n.id,s.revision,s.epoch,action].join('/'),
    valid:current=>current?.setup?.revision===s.revision && current.setup.epoch===s.epoch && current.setup.phase===s.phase};
}
