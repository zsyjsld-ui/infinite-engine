//! Presentation-only recovery. Every displayed segment uses the collision
//! oracle; an obstructed correction gets a bounded resumable route. It never
//! changes the confirmed/predicted position or chooses a server destination.
use std::collections::VecDeque;
use infinite_core::{CollisionMap,GridPosition,NavigationBudget,PathTask};

#[derive(Clone,Copy,Debug)]
pub struct DisplaySample{pub position:GridPosition,pub work:u32,pub waiting:bool,pub failures:u32,pub normal_motion:bool}
pub struct DisplayTrack{
    position:Option<GridPosition>,last_us:u64,credit:u64,rate_credit:u64,
    prediction_reference:Option<(i64,i64)>,
    stationary_recovering:bool,
    damped_mode:bool,
    task:Option<PathTask>,path:VecDeque<GridPosition>,failed_at:Option<u64>,failures:u32,
}
impl Default for DisplayTrack{fn default()->Self{Self{position:None,last_us:0,credit:0,rate_credit:0,prediction_reference:None,stationary_recovering:false,damped_mode:false,task:None,path:VecDeque::new(),failed_at:None,failures:0}}}
impl DisplayTrack{
    pub fn reset(&mut self){let damped=self.damped_mode;*self=Self::default();self.damped_mode=damped;}
    pub fn set_damped_mode(&mut self,enabled:bool){self.damped_mode=enabled;}
    pub fn damped_mode(&self)->bool{self.damped_mode}
    /// Ensure a dynamically placed map obstacle never traps a remote display
    /// cursor on an unwalkable start point where path recovery would fail.
    pub fn ensure_walkable(&mut self,map:&CollisionMap,safe:GridPosition){
        if self.position.is_some_and(|p|!map.is_walkable(p)) && map.is_walkable(safe){
            self.position=Some(safe);
            self.task=None;self.path.clear();self.failed_at=None;
            self.credit=0;self.rate_credit=0;
        }
    }
    /// Recover toward a newer confirmed stationary point while the final stop
    /// is pending. This is only correction, never ordinary movement. Preserve
    /// the actual prediction reference so a subsequent input remains responsive.
    pub(crate) fn settle_stationary(&mut self,map:&CollisionMap,prediction:GridPosition,confirmed:GridPosition,now:u64,speed:u16,allowance:u32)->DisplaySample{
        self.prediction_reference=Some((i64::from(prediction.x),i64::from(prediction.y)));
        let before=self.position;
        let shown=self.follow_paced(map,confirmed,now,speed,allowance,true,0,None,50_000,None);
        self.stationary_recovering=before.is_some()&&shown.position!=confirmed;
        shown
    }
    /// Rebase the prediction reference without moving the displayed actor.
    /// Called at the same timestamp on both sides of authority reconciliation;
    /// the difference is correction debt, not newly simulated movement.
    pub fn rebase_prediction(&mut self,before:GridPosition,after:GridPosition){
        if let Some((x,y))=self.prediction_reference.as_mut(){
            *x=x.saturating_add(i64::from(after.x)-i64::from(before.x));
            *y=y.saturating_add(i64::from(after.y)-i64::from(before.y));
        }
    }
    /// Local motion is responsive; only the remaining presentation error uses
    /// slow recovery. Remote snapshots still use `update` for interpolation.
    pub fn update_prediction(&mut self,map:&CollisionMap,target:GridPosition,now:u64,speed:u16,allowance:u32)->DisplaySample{
        self.update_local(map,target,now,speed,allowance,None)
    }
    /// `confirmed_continuation` permits following already confirmed progress
    /// when the prediction time horizon is exhausted. It never extends target.
    pub fn update_local(&mut self,map:&CollisionMap,target:GridPosition,now:u64,speed:u16,allowance:u32,confirmed_continuation:Option<(i64,i64)>)->DisplaySample{
        self.update_local_with_hold(map,target,now,speed,allowance,confirmed_continuation,0)
    }
    /// Local presentation update with optional stationary stop-jitter deadband.
    /// When `stationary_hold_radius > 0` and the actor is resting on a clear,
    /// walkable position within that bounded envelope of `target` (and not
    /// already recovering from a larger or obstructed desync), hold the display
    /// steady instead of slowly gliding a stationary actor across the floor.
    /// Any held residual offset blends smoothly away as soon as motion resumes.
    pub fn update_local_with_hold(&mut self,map:&CollisionMap,target:GridPosition,now:u64,speed:u16,allowance:u32,confirmed_continuation:Option<(i64,i64)>,stationary_hold_radius:u64)->DisplaySample{
        let dt=now.saturating_sub(self.last_us).min(50_000);
        let original=self.position;
        let mut blocked_motion=0;
        if confirmed_continuation.is_some(){blocked_motion=u64::from(speed)*dt/1_000_000;}
        else if let (Some(position),Some((x,y)))=(self.position,self.prediction_reference){
            if dt>0&&position!=target{
                let dx=i128::from(target.x)-i128::from(x);let dy=i128::from(target.y)-i128::from(y);
                let squared=(dx*dx+dy*dy)as u128;let root=squared.isqrt();let length=root+u128::from(root*root<squared);
                // Bound a resumed frame, allowing only integer projection rounding.
                let amount=length.min(u128::from((u64::from(speed)*dt).div_ceil(1_000_000)+2));
                if length>0&&(self.task.is_some()||self.path.len()>1){
                    // The predicted actor may already be around the corner.
                    // Translating its new tangent here restarts recovery every
                    // frame and can strand a budgeted search. Spend normal
                    // motion on the existing safe continuation instead.
                    blocked_motion=amount as u64;
                }else if length>0{
                    let nx=i128::from(position.x)+dx*amount as i128/length as i128;
                    let ny=i128::from(position.y)+dy*amount as i128/length as i128;
                    if let (Ok(x),Ok(y))=(i32::try_from(nx),i32::try_from(ny)){
                        let next=GridPosition{x,y};
                        if map.segment_is_clear(position,next){
                            self.position=Some(next);
                            if next!=position{self.task=None;self.path.clear();self.failed_at=None;}
                        }else{blocked_motion=amount as u64;}
                    }
                }
            }
        }
        if dt>0||self.prediction_reference.is_none(){self.prediction_reference=Some((i64::from(target.x),i64::from(target.y)));}
        let translated=self.position;
        if stationary_hold_radius==0||confirmed_continuation.is_some()||blocked_motion>0||original!=translated{
            self.stationary_recovering=false;
        }else if let Some(position)=translated{
            if position==target{
                self.stationary_recovering=false;
            }else if !self.stationary_recovering&&map.is_walkable(position)&&map.segment_is_clear(position,target){
                let dx=i128::from(target.x)-i128::from(position.x);
                let dy=i128::from(target.y)-i128::from(position.y);
                let dist_sq=(dx*dx+dy*dy)as u128;
                let cap=u128::from(stationary_hold_radius);
                if dist_sq<=cap*cap{
                    self.last_us=now;
                    self.task=None;self.path.clear();self.failed_at=None;
                    self.credit=0;self.rate_credit=0;
                    return DisplaySample{position,work:0,waiting:false,failures:self.failures,normal_motion:false};
                }
                self.stationary_recovering=true;
            }else{
                self.stationary_recovering=true;
            }
        }
        let mut shown=self.follow_paced(map,target,now,speed,allowance,true,blocked_motion,
            confirmed_continuation,50_000,original.filter(|_| original!=translated));
        // Two clear subsegments can still form a blocked rendered chord at a
        // corner. Keep the safe normal-motion endpoint and resume next frame.
        if original.is_some_and(|from|!map.segment_is_clear(from,shown.position)){
            shown.position=translated.unwrap();self.position=translated;
            shown.normal_motion=false;self.task=None;self.path.clear();
        }
        if shown.position==target{self.stationary_recovering=false;}
        shown.normal_motion|=original!=translated;
        shown
    }
    pub fn update(&mut self,map:&CollisionMap,target:GridPosition,now:u64,speed:u16,allowance:u32)->DisplaySample{
        self.follow_paced(map,target,now,speed,allowance,false,0,None,50_000,None)
    }
    /// Smoothly interpolate a remote snapshot across its authoritative update
    /// interval `span_us` (e.g. `200_000` us for 5 Hz outer-ring LOD actors)
    /// without lunging at 2x-4x speed and freezing between stride ticks.
    pub fn update_paced(&mut self,map:&CollisionMap,target:GridPosition,now:u64,speed:u16,span_us:u64,allowance:u32)->DisplaySample{
        self.follow_paced(map,target,now,speed,allowance,false,0,None,span_us,None)
    }
    /// Follow a continuous timeline-interpolated / dead-reckoned remote target:
    /// tracks 1:1 during normal 1.0x timeline motion while smoothly damping
    /// post-stall trajectory corrections at `1.35x` speed and detouring around obstacles.
    pub fn update_timeline(&mut self,map:&CollisionMap,desired:GridPosition,now:u64,speed:u16,allowance:u32)->DisplaySample{
        let Some(mut position)=self.position else{
            self.position=Some(desired);
            self.last_us=now;
            return DisplaySample{position:desired,work:0,waiting:false,failures:self.failures,normal_motion:false};
        };
        let dt=now.saturating_sub(self.last_us).min(50_000);
        self.last_us=now;
        if dt==0{
            return DisplaySample{position,work:0,waiting:self.task.is_some(),failures:self.failures,normal_motion:false};
        }
        if position==desired{
            self.task=None;self.path.clear();self.failed_at=None;self.credit=0;self.rate_credit=0;
            return DisplaySample{position,work:0,waiting:false,failures:self.failures,normal_motion:false};
        }
        let mut work=0;
        if map.segment_is_clear(position,desired){
            self.task=None;self.path.clear();self.failed_at=None;self.path.push_back(desired);
        }else if self.path.is_empty(){
            if self.task.is_none()&&self.failed_at!=Some(now/50_000){
                self.task=Some(PathTask::new(position,desired));
            }
            if let Some(task)=self.task.as_mut(){
                let mut budget=NavigationBudget::new(allowance);
                let result=task.advance(map,&mut budget);
                work=budget.used();
                if let Some(result)=result{
                    self.task=None;
                    match result{
                        Ok(path)=>{self.path.extend(path.waypoints());self.failed_at=None;}
                        Err(_)=>{self.failures=self.failures.saturating_add(1);self.failed_at=Some(now/50_000);}
                    }
                }
            }
        }
        if let Some(&next)=self.path.front(){
            let dx=i128::from(next.x)-i128::from(position.x);
            let dy=i128::from(next.y)-i128::from(position.y);
            let squared=(dx*dx+dy*dy)as u128;
            let root=squared.isqrt();
            let length=(root+u128::from(root*root<squared))as u64;
            let rate=(u64::from(speed).max(160)*27)/20; // 1.35x max catch-up damping rate
            let rate_num=rate*dt+self.rate_credit;
            self.rate_credit=rate_num%1_000_000;
            let amount=(rate_num/1_000_000).min(length);
            let candidate=if length<=2||amount>=length{
                next
            }else{
                GridPosition{
                    x:(i128::from(position.x)+(dx*i128::from(amount))/i128::from(length))as i32,
                    y:(i128::from(position.y)+(dy*i128::from(amount))/i128::from(length))as i32,
                }
            };
            if map.segment_is_clear(position,candidate){
                position=candidate;
                if position==next{self.path.pop_front();}
            }else{
                self.rate_credit=0;
                self.path.clear();
            }
        }
        self.position=Some(position);
        DisplaySample{position,work,waiting:self.task.is_some(),failures:self.failures,normal_motion:false}
    }
    fn follow_paced(&mut self,map:&CollisionMap,target:GridPosition,now:u64,speed:u16,allowance:u32,soft:bool,normal_budget:u64,normal_heading:Option<(i64,i64)>,span_us:u64,motion_start:Option<GridPosition>)->DisplaySample{
        let Some(mut position)=self.position else{self.position=Some(target);self.last_us=now;return DisplaySample{position:target,work:0,waiting:false,failures:self.failures,normal_motion:false};};
        let dt=now.saturating_sub(self.last_us).min(50_000);self.last_us=now;
        if dt==0{return DisplaySample{position,work:0,waiting:self.task.is_some(),failures:self.failures,normal_motion:false};}
        if position==target{self.task=None;self.path.clear();self.failed_at=None;self.credit=0;self.rate_credit=0;return DisplaySample{position,work:0,waiting:false,failures:self.failures,normal_motion:false};}
        let mut work=0;let mut normal_motion=false;
        if map.segment_is_clear(position,target){self.task=None;self.path.clear();self.failed_at=None;self.path.push_back(target);}
        else if self.path.is_empty(){
            if self.task.is_none()&&self.failed_at!=Some(now/50_000){self.task=Some(PathTask::new(position,target));}
            if let Some(task)=self.task.as_mut(){let mut budget=NavigationBudget::new(allowance);let result=task.advance(map,&mut budget);work=budget.used();
                if let Some(result)=result{self.task=None;match result{Ok(path)=>{self.path.extend(path.waypoints());self.failed_at=None;},Err(_)=>{self.failures=self.failures.saturating_add(1);self.failed_at=Some(now/50_000);}}}
            }
        }
        if let Some(&next)=self.path.front(){
            let dx=i128::from(next.x)-i128::from(position.x);let dy=i128::from(next.y)-i128::from(position.y);let squared=(dx*dx+dy*dy)as u128;let root=squared.isqrt();let length=(root+u128::from(root*root<squared))as u64;
            let stride_cap=(u128::from(speed.max(160))*u128::from(span_us)*5)/4_000_000;
            let paced=!soft&&span_us>50_000&&u128::from(length)<=stride_cap.max(64);
            let correction=if paced{
                let rate=(u64::from(speed).max(160)*17)/16;
                let rate_numerator=rate*dt+self.rate_credit;
                self.rate_credit=rate_numerator%1_000_000;
                self.credit=0;
                u128::from(rate_numerator/1_000_000)
            }else if soft&&self.damped_mode{
                if length>6_080&&map.segment_is_clear(position,next){
                    self.credit=0;
                    self.rate_credit=0;
                    u128::from(length)
                }else{
                    let recovery_us=115_000u64;
                    let fractional=u128::from(length)*u128::from(dt)*1_000_000/u128::from(recovery_us+dt)+u128::from(self.credit);
                    let rate=(u64::from(speed).max(160)*37)/20;
                    let rate_numerator=rate*dt+self.rate_credit;
                    self.rate_credit=rate_numerator%1_000_000;
                    self.credit=(fractional%1_000_000)as u64;
                    let mut amount = (fractional/1_000_000).min(u128::from(rate_numerator/1_000_000));
                    // A delayed acknowledgement can put the replay behind a
                    // still-running player. Spend at most 3/4 of this frame's
                    // forward travel on opposing correction. Leave lateral
                    // recovery, stationary actors and path detours untouched.
                    if let Some(start) = motion_start.filter(|_| next == target) {
                        let vx = i128::from(position.x) - i128::from(start.x);
                        let vy = i128::from(position.y) - i128::from(start.y);
                        let opposing = -(vx * dx + vy * dy);
                        if opposing > 0 {
                            let cap = 3 * (vx * vx + vy * vy) * i128::from(length) / (4 * opposing);
                            amount = amount.min(cap as u128);
                        }
                    }
                    amount
                }
            }else{
                let recovery_us=if soft{250_000}else{25_000};
                let fractional=u128::from(length)*u128::from(dt)*1_000_000/u128::from(recovery_us+dt)+u128::from(self.credit);
                let rate=if soft{u64::from(speed).max(160)/4}else{u64::from(speed).max(160)*2};
                let rate_numerator=rate*dt+if soft{self.rate_credit}else{0};
                self.rate_credit=rate_numerator%1_000_000;
                self.credit=(fractional%1_000_000)as u64;
                (fractional/1_000_000).min(u128::from(rate_numerator/1_000_000))
            };
            // A correction behind/perpendicular to confirmed travel is still
            // slow recovery, not authority-driven forward motion.
            let normal=if normal_heading.is_none_or(|(x,y)|dx*i128::from(x)+dy*i128::from(y)>0){normal_budget}else{0};
            let amount=(correction+u128::from(normal)).min(u128::from(length))as u64;
            let component=|d:i128|{let product=d*i128::from(amount);if soft{product.signum()*((product.abs()+i128::from(length/2))/i128::from(length))}else{product/i128::from(length)}};
            let candidate=if length<=2||amount>=length{next}else{GridPosition{x:(i128::from(position.x)+component(dx))as i32,y:(i128::from(position.y)+component(dy))as i32}};
            if map.segment_is_clear(position,candidate){if candidate==position&&amount>0{self.credit=self.credit.saturating_add(amount*1_000_000).min(2_000_000);}normal_motion=normal>0&&candidate!=position;position=candidate;if position==next{self.path.pop_front();}}
            else{self.credit=0;self.path.clear();}
        }
        self.position=Some(position);DisplaySample{position,work,waiting:self.task.is_some(),failures:self.failures,normal_motion}
    }
}
